"""Read-only inventories of Cargo's private build layout.

CargoDirectories consumes decoded `cargo metadata --format-version 1` output;
it never invokes Cargo. BuildProfile recognizes the legacy .fingerprint/deps
layout and the per-unit build/<package>/<16-hex-hash> layout. Paths are reported
without resolving symlinks or descending into arbitrary build-script OUT_DIRs.

An unknown or unsafe profile has known_layout=False and empty inventories:
callers must let Cargo decide instead of using a freshness or seeding shortcut.
These are snapshots, not leases. Retention, locking and mutation belong to the
caller, including revalidation before deleting anything.
"""

from __future__ import annotations

from dataclasses import dataclass
import json
import os
from pathlib import Path
import re
import stat
import sys


UNIT_HASH = re.compile(r"[0-9a-f]{16}")
LEGACY_UNIT = re.compile(r"(.+)-([0-9a-f]+)")
EXAMPLE_OUTPUT = re.compile(r"(.+)-([0-9a-f]{16})")
HASHED_LIBRARY = re.compile(r"lib.+-[0-9a-f]{16}\.(rlib|rmeta)")
# The scratch directory rustc writes crate metadata through beside its output
# (tempfile's "rmeta" prefix and six random letters or digits). One whose
# rustc was killed outlives it.
# The other, where it assembles an rlib or staticlib (tempfile's ".tmp"
# prefix and six random letters or digits, then ".temp-archive").
RUSTC_SCRATCH = re.compile(r"rmeta[0-9A-Za-z]{6}|\.tmp[0-9A-Za-z]{6}\.temp-archive")
# The installation that the switch contract tests in crates/cagents-host make
# beside the program they test, which outlives a test that was killed.
TEST_SCRATCH = re.compile(r"switch-contract-[0-9A-Za-z]{6}")
PROFILE_PARTS = (".fingerprint", "deps", "build")
PROFILE_MARKERS = {*PROFILE_PARTS, "incremental"}
PROFILE_LOCKS = (".cargo-lock", ".cargo-artifact-lock", ".cargo-build-lock")
CARGO_AUXILIARY_DIRS = {"doc", "tmp"}


def _directory(path, *, parents_checked=False):
    """Require real directory components, allowing an absent final directory."""
    components = (path,) if parents_checked else (*reversed(path.parents), path)
    for component in components:
        try:
            mode = component.lstat().st_mode
        except FileNotFoundError:
            return False
        if not stat.S_ISDIR(mode):
            raise ValueError(f"not a real directory: {component}")
    return True


def _entry_modes(path, *, parents_checked=False, skip_unsafe=False):
    try:
        if not _directory(path, parents_checked=parents_checked):
            return
        entries = sorted(path.iterdir())
    except (OSError, ValueError):
        if skip_unsafe:
            return
        raise
    for entry in entries:
        try:
            mode = entry.lstat().st_mode
        except OSError:
            if skip_unsafe:
                continue
            raise
        if stat.S_ISLNK(mode) and not skip_unsafe:
            raise ValueError(f"symlink in build inventory: {entry}")
        # Best-effort discovery still uses symlink names as layout markers.
        # A linked marker must not turn a profile into a target-triple parent.
        yield entry, mode


def _entries(path, *, parents_checked=False):
    return tuple(entry for entry, _ in _entry_modes(path, parents_checked=parents_checked))


def _files(path, suffix):
    return tuple(entry for entry in _entries(path)
                 if entry.suffix == suffix and stat.S_ISREG(entry.lstat().st_mode))


def _files_named(entries, name):
    files = tuple(entry for entry in entries if entry.name == name)
    if any(not stat.S_ISREG(entry.lstat().st_mode) for entry in files):
        raise ValueError(f"not a regular Cargo record: {files[0]}")
    return files


def _has_fingerprints(profile):
    """A marker check for retention, which surveys and locks the tree itself."""
    if _directory(profile / ".fingerprint"):
        return True
    for package in _entries(profile / "build"):
        if not stat.S_ISDIR(package.lstat().st_mode):
            continue
        if any(UNIT_HASH.fullmatch(unit.name) and _directory(unit / "fingerprint")
               for unit in _entries(package) if stat.S_ISDIR(unit.lstat().st_mode)):
            return True
    return False


def _has_unit_directories(profile):
    """Detect an output boundary even if no fingerprint was published."""
    for package in _entries(profile / "build"):
        if not stat.S_ISDIR(package.lstat().st_mode):
            continue
        children = _entries(package)
        if LEGACY_UNIT.fullmatch(package.name) and any(
                entry.name in {"out", "output", "root-output"} for entry in children):
            return True
        if any(UNIT_HASH.fullmatch(unit.name) and stat.S_ISDIR(unit.lstat().st_mode)
               for unit in children):
            return True
    return False


def _empty(directory):
    with os.scandir(directory) as entries:
        return next(entries, None) is None


def _profile_paths(build, *, skip_unsafe=False):
    for first, mode in _entry_modes(build, skip_unsafe=skip_unsafe):
        if first.name.startswith(".") or not stat.S_ISDIR(mode):
            continue
        entries = tuple(_entry_modes(first, parents_checked=True, skip_unsafe=skip_unsafe))
        has_markers = PROFILE_MARKERS.intersection(entry.name for entry, _ in entries)
        if first.name in CARGO_AUXILIARY_DIRS and not has_markers:
            continue
        children = [entry for entry, mode in entries
                    if not entry.name.startswith(".") and stat.S_ISDIR(mode)]
        if not children or has_markers:
            yield first
        else:
            for child in children:
                if child.name not in CARGO_AUXILIARY_DIRS or PROFILE_MARKERS.intersection(
                        entry.name for entry, _ in _entry_modes(child, parents_checked=True,
                                                                 skip_unsafe=skip_unsafe)):
                    yield child


def cargo_output_root(path, names):
    """Identify Cargo-owned target or tagged intermediate output."""
    if ".rustc_info.json" in names:
        return True
    if "CACHEDIR.TAG" not in names:
        return False
    # CACHEDIR.TAG is generic. A nested Cargo target does not establish
    # ownership of its tagged ancestor or that ancestor's other files.
    for profile, mode in _entry_modes(path, skip_unsafe=True):
        try:
            if (not profile.name.startswith(".") and stat.S_ISDIR(mode)
                    and _has_fingerprints(profile)):
                return True
        except (OSError, ValueError):
            continue
    return False


def incremental_directories(build):
    """Profile-level rustc caches, excluding similarly named package data.

    An unreadable or symlinked structure raises so a caller that repairs
    interrupted caches cannot mark it as verified.
    """
    return tuple(profile / "incremental" for profile in _profile_paths(Path(build))
                 if _directory(profile / "incremental"))


def profile_directories(build):
    """Every profile's directory in a build directory. Raises as above."""
    return tuple(_profile_paths(Path(build)))


def prunable_incremental_directories(build, *, require_fingerprints):
    """Pruning candidates, verified individually so unsafe profiles can be skipped."""
    for profile in _profile_paths(Path(build), skip_unsafe=True):
        incremental = profile / "incremental"
        try:
            if _directory(incremental) and (not require_fingerprints or _has_fingerprints(profile)):
                yield incremental
        except (OSError, ValueError):
            continue


@dataclass(frozen=True)
class ArtifactUnit:
    package: str
    unit_hash: str
    fingerprint: Path
    # Legacy units consist of a fingerprint followed by matching deps/build
    # entries. New units consist of one whole directory. This is membership,
    # not permission to evict any of these paths.
    parts: tuple[Path, ...]
    dependency_lists: tuple[Path, ...] = ()
    build_script_outputs: tuple[Path, ...] = ()

    @property
    def invalidation_path(self):
        """Removing this path makes Cargo rebuild the unit."""
        return self.parts[0]

    @property
    def package_invalidation_path(self):
        """Remove a local package from an explicitly copied build."""
        return self.fingerprint if self.invalidation_path == self.fingerprint else self.invalidation_path.parent


@dataclass(frozen=True)
class BuildProfile:
    target_directory: Path
    build_directory: Path
    layout: str | None = None
    units: tuple[ArtifactUnit, ...] = ()
    dependency_lists: tuple[Path, ...] = ()
    build_script_outputs: tuple[Path, ...] = ()
    seed_parts: tuple[Path, ...] = ()
    clone_probe: Path | None = None
    # rustc's scratch directories in deps/ and a test's beside it, recognized
    # only for a caller handling old build debris; see RUSTC_SCRATCH and
    # TEST_SCRATCH.
    scratch: tuple[Path, ...] = ()
    # For such a caller too, outputs in examples/ named after a unit no
    # fingerprint is left of: Cargo builds a unit again without one, so
    # nothing reads them.
    unclaimed: tuple[Path, ...] = ()

    @property
    def known_layout(self):
        return self.layout is not None

    @classmethod
    def read(cls, target_directory, build_directory, *, allow_unfingerprinted=False,
             pass_strays=False):
        """Inventory one profile; any uncertain private structure disables it.

        Dependency lists include public product .d files, legacy deps/*.d and
        per-unit out/*.d. Build-script output means only Cargo's output or
        run/stdout file, never similarly named files inside an OUT_DIR.
        A caller handling old build debris may allow recognizable outputs
        with missing fingerprints, and rustc's scratch directories in deps/.
        A caller that only removes what it finds may also pass over the
        directories beside the profile's own that hold no unit's output:
        empty ones, such as the `extensions/` a program run from the profile
        made beside itself, and `doc/`, where a build script such as stylo's
        writes documentation. What a killed test left there is scratch, as
        rustc's is.
        They are never members of an evictable unit and do not by themselves
        establish a known layout.
        """
        target, build = Path(target_directory), Path(build_directory)
        unknown = cls(target, build)
        try:
            if not _directory(build):
                return unknown
            # Do not mistake a supported subset for a complete private layout
            # when Cargo introduces another directory alongside it.
            entries = _entries(build, parents_checked=True)
            scratch = []
            for entry in entries:
                if pass_strays and TEST_SCRATCH.fullmatch(entry.name) and stat.S_ISDIR(entry.lstat().st_mode):
                    scratch.append(entry)
                    continue
                if (stat.S_ISDIR(entry.lstat().st_mode)
                        and entry.name not in PROFILE_MARKERS | {"examples"}
                        and not (pass_strays and (entry.name == "doc" or _empty(entry)))):
                    return unknown
            seed_parts = tuple(entry for entry in entries if entry.name in PROFILE_PARTS)
            fingerprints = build / ".fingerprint"
            legacy = _directory(fingerprints, parents_checked=True)
            units = []
            legacy_units = {}
            legacy_hashes = {}
            for fingerprint in _entries(fingerprints, parents_checked=True):
                match = LEGACY_UNIT.fullmatch(fingerprint.name)
                if not match or not _directory(fingerprint, parents_checked=True):
                    return unknown
                package, unit_hash = match.groups()
                if unit_hash in legacy_hashes and not allow_unfingerprinted:
                    return unknown
                key = (package, unit_hash)
                legacy_units[key] = fingerprint
                legacy_hashes.setdefault(unit_hash, []).append(key)

            outputs = {key: [] for key in legacy_units}
            dependencies = list(_files(target, ".d"))
            probe = None
            for output in _entries(build / "deps", parents_checked=True):
                match = LEGACY_UNIT.fullmatch(output.name.split(".", 1)[0])
                mode = output.lstat().st_mode
                if allow_unfingerprinted and stat.S_ISDIR(mode) and RUSTC_SCRATCH.fullmatch(output.name):
                    scratch.append(output)
                    continue
                if not stat.S_ISREG(mode):
                    return unknown
                matching = legacy_hashes.get(match[2], ()) if match else ()
                if len(matching) > 1:
                    return unknown
                if matching:
                    outputs[matching[0]].append(output)
                elif not (legacy and allow_unfingerprinted and match):
                    return unknown
                elif output.suffix == ".d":
                    dependencies.append(output)
                probe = probe or output
            # An example's outputs, named after its unit; the uplifted copy
            # beside them, and anything else there, belongs to no unit.
            # Cargo makes no symbolic links there: one makes the layout
            # unknown, as in deps/.
            unclaimed = []
            for output in _entries(build / "examples", parents_checked=True):
                match = EXAMPLE_OUTPUT.fullmatch(output.name.split(".", 1)[0])
                if not match or not stat.S_ISREG(output.lstat().st_mode):
                    continue
                matching = legacy_hashes.get(match[2], ())
                if len(matching) == 1:
                    outputs[matching[0]].append(output)
                elif not matching and allow_unfingerprinted and legacy:
                    unclaimed.append(output)

            modern = False
            legacy_script_outputs = {}
            orphaned_script_outputs = []
            for package in _entries(build / "build", parents_checked=True):
                if not _directory(package, parents_checked=True):
                    return unknown
                # A legacy build directory is named exactly like its
                # fingerprint. A modern package whose name merely ends in a
                # legacy unit's hash is read as a modern package below.
                match = LEGACY_UNIT.fullmatch(package.name)
                linked_legacy = legacy and match and match.groups() in legacy_units
                children = _entries(package, parents_checked=True)
                unit_names = tuple(entry for entry in children if UNIT_HASH.fullmatch(entry.name))
                if linked_legacy:
                    # Unit-hash directories would make it a modern package
                    # too, and the name cannot say which it is.
                    if unit_names:
                        return unknown
                    # Do not inspect the contents of a legacy OUT_DIR.
                    outputs[match.groups()].append(package)
                    legacy_script_outputs[match.groups()] = _files_named(children, "output")
                    continue
                if (allow_unfingerprinted and match and not unit_names
                        and all(entry.name in {"out", "output", "stderr", "root-output",
                                               "invoked.timestamp", "build-script-build"}
                                or entry.name == f"build_script_build-{match[2]}"
                                or entry.name == f"build_script_build-{match[2]}.d"
                                for entry in children)):
                    orphaned_script_outputs.extend(_files_named(children, "output"))
                    continue
                if not children:
                    if allow_unfingerprinted:
                        continue  # The last modern unit may have been evicted.
                    return unknown
                for unit in children:
                    if not UNIT_HASH.fullmatch(unit.name) or not _directory(unit, parents_checked=True):
                        return unknown
                    unit_entries = _entries(unit, parents_checked=True)
                    if any(entry.name not in {"fingerprint", "out", "run"} for entry in unit_entries):
                        return unknown
                    fingerprint = unit / "fingerprint"
                    fingerprinted = _directory(fingerprint, parents_checked=True)
                    if not fingerprinted and not allow_unfingerprinted:
                        return unknown
                    # Check the structural directories without walking files
                    # generated beneath out/. Only immediate .d lists count.
                    if fingerprinted:
                        _entries(fingerprint, parents_checked=True)
                    out_files = tuple(entry for entry in _entries(unit / "out", parents_checked=True)
                                      if stat.S_ISREG(entry.lstat().st_mode))
                    unit_dependencies = tuple(path for path in out_files if path.suffix == ".d")
                    script_outputs = _files_named(_entries(unit / "run", parents_checked=True), "stdout")
                    if not probe and out_files:
                        probe = out_files[0]
                    if not fingerprinted:
                        dependencies.extend(unit_dependencies)
                        orphaned_script_outputs.extend(script_outputs)
                        continue
                    units.append(ArtifactUnit(package.name, unit.name, fingerprint,
                                              (unit,), unit_dependencies, script_outputs))
                    modern = True

            for (package, unit_hash), fingerprint in legacy_units.items():
                _entries(fingerprint, parents_checked=True)
                unit_outputs = outputs[package, unit_hash]
                parts = (fingerprint, *unit_outputs)
                unit_dependencies = tuple(path for path in unit_outputs
                                          if path.parent in (build / "deps", build / "examples")
                                          and path.suffix == ".d")
                units.append(ArtifactUnit(package, unit_hash, fingerprint, parts,
                                          unit_dependencies, legacy_script_outputs.get((package, unit_hash), ())))

            if not legacy and not modern:
                return unknown
            units.sort(key=lambda unit: (unit.package, unit.unit_hash, unit.fingerprint))
            dependencies.extend(path for unit in units for path in unit.dependency_lists)
            script_outputs = tuple(sorted((
                *orphaned_script_outputs, *(path for unit in units for path in unit.build_script_outputs))))
            layout = "mixed" if legacy and modern else "legacy" if legacy else "unit"
            return cls(target, build, layout, tuple(units), tuple(sorted(set(dependencies))),
                       script_outputs, seed_parts, probe, tuple(scratch), tuple(unclaimed))
        except (OSError, ValueError):
            return unknown


@dataclass(frozen=True)
class CargoDirectories:
    target_directory: Path
    build_directory: Path

    @classmethod
    def from_metadata(cls, metadata):
        """Return None for unusable metadata; older Cargo omits build_directory."""
        if not isinstance(metadata, dict):
            return None
        target = _absolute_path(metadata.get("target_directory"))
        build = _build_directory(metadata)
        if target is None or build is None:
            return None
        return cls(target, build)

    def profile(self, relative, *, allow_unfingerprinted=False, pass_strays=False):
        """Read <profile> or <target-triple>/<profile>, never arbitrary subtrees."""
        relative = Path(relative)
        if relative.is_absolute() or len(relative.parts) not in (1, 2) or ".." in relative.parts:
            raise ValueError("expected a profile or target-triple/profile")
        return BuildProfile.read(self.target_directory / relative, self.build_directory / relative,
                                 allow_unfingerprinted=allow_unfingerprinted,
                                 pass_strays=pass_strays)

    def debris_profiles(self):
        """The profiles a caller that only removes old output can work on,
        and the directories of those it cannot read, whose units all stay."""
        profiles = self.profiles(allow_unfingerprinted=True, skip_unsafe=True, pass_strays=True)
        # Only what holds Cargo's output: target/ also holds directories of
        # other tools' files, such as cargo-timings, which no profile is.
        unreadable = [profile.build_directory for profile in profiles if not profile.known_layout and (
            profile.build_directory == self.build_directory or any(
                os.path.lexists(profile.build_directory / marker) for marker in PROFILE_MARKERS))]
        return tuple(profile for profile in profiles if profile.known_layout), unreadable

    def profiles(self, *, allow_unfingerprinted=False, skip_unsafe=False, pass_strays=False):
        """Discover profiles at Cargo's two depths, without entering their outputs.

        Unknown candidates remain explicit unknown snapshots. A caller must
        not treat an empty inventory as proof that a shortcut is safe. Retention
        callers can opt into a partial inventory that skips unsafe entries.
        """
        try:
            return tuple(self.profile(profile.relative_to(self.build_directory),
                                      allow_unfingerprinted=allow_unfingerprinted,
                                      pass_strays=pass_strays)
                         for profile in _profile_paths(self.build_directory, skip_unsafe=skip_unsafe))
        except (OSError, ValueError):
            # Do not return a partial tree as a complete inventory.
            return (BuildProfile(self.target_directory, self.build_directory),)


def _newest_file(path):
    """The latest time any file under `path` was read or written, and the
    bytes they hold. By its regular files alone: looking through a directory
    reads it and the symbolic links in it."""
    newest, size = 0.0, 0
    for directory, _names, files in os.walk(path):
        for name in files:
            try:
                status = os.lstat(os.path.join(directory, name))
            except OSError:
                continue
            if stat.S_ISREG(status.st_mode):
                newest = max(newest, status.st_atime, status.st_mtime)
            size += status.st_blocks * 512
    return newest, size


def last_use(parts):
    """When a build last read or wrote any of `parts`, and the bytes removing
    each frees; None when one is gone or is neither file nor directory."""
    newest, sizes = 0.0, []
    for path in parts:
        try:
            status = path.lstat()
        except OSError:
            return None
        if stat.S_ISDIR(status.st_mode):
            used, size = _newest_file(path)
            if RUSTC_SCRATCH.fullmatch(path.name) or TEST_SCRATCH.fullmatch(path.name):
                # It may hold nothing yet.
                used = max(used, status.st_mtime)
        elif stat.S_ISREG(status.st_mode):
            # The copy Cargo links beside the target or in examples/ keeps an
            # executable's blocks.
            used = max(status.st_atime, status.st_mtime)
            size = status.st_blocks * 512 if status.st_nlink == 1 else 0
        else:
            return None
        newest = max(newest, used)
        sizes.append(size)
    return newest, tuple(sizes)


def _workspace_member(unit):
    """Whether `unit` compiles a crate of the workspace, by the first source
    its dependency list names: relative, and outside vendor/. Cargo names
    those of other crates by absolute path, and vendored crates are as dear
    to build again as any other dependency. Read without marking it read,
    which would make the unit look used."""
    for listed in unit.dependency_lists:
        try:
            descriptor = os.open(listed, os.O_RDONLY | getattr(os, "O_NOATIME", 0))
        except OSError:
            continue
        with open(descriptor, "rb") as file:
            line = file.readline(65536)
        _, colon, sources = line.partition(b": ")
        sources = sources.split()
        if colon and sources:
            return not sources[0].startswith((b"/", b"vendor/"))
    return False


@dataclass(frozen=True)
class DatedOutput:
    """A unit, or debris no unit owns, with when a build last used it."""
    # A unit's invalidation path is first: moving that away makes Cargo build
    # the unit again even if a later part cannot be moved.
    parts: tuple[Path, ...]
    sizes: tuple[int, ...]
    used: float
    unit: ArtifactUnit | None = None

    def unused_since(self, cutoff, workspace_cutoff):
        """Whether no build has used it since `cutoff`, or since the later
        `workspace_cutoff` when it is a workspace member's unit."""
        if self.used < cutoff:
            return True
        return self.used < workspace_cutoff and self.workspace_member()

    def workspace_member(self):
        return self.unit is not None and _workspace_member(self.unit)


def date_next_use(unit):
    """Has the next build that looks at `unit` leave the time it did.

    Under relatime a read updates an access time only when that is a day old
    or no later than the file's last change, so a small crate every build
    needs, compiled yesterday, looks older than a large one nobody will use
    again. Setting a file's times to what they are counts as such a change."""
    for directory, _names, files in os.walk(unit.fingerprint):
        for name in files:
            path = os.path.join(directory, name)
            try:
                status = os.lstat(path)
                if stat.S_ISREG(status.st_mode):
                    os.utime(path, ns=(status.st_atime_ns, status.st_mtime_ns), follow_symlinks=False)
            except OSError:
                continue


def dated_outputs(profile):
    """Everything in a profile that can go on its own, dated by its last use.

    Cargo reads the fingerprint of every unit in a build's graph, whether or
    not it compiles it, so a unit's fingerprint dates it: the rlib of a build
    dependency or a compiled build script is read only when it is built
    again, and judged by itself would look unused in a lane that builds
    daily. A unit is as recent as the latest used of its parts. Means nothing
    where the file system keeps no access times.
    """
    for path in (*profile.scratch, *profile.unclaimed):
        dated = last_use((path,))
        if dated is not None:
            yield DatedOutput((path,), dated[1], dated[0])
    for unit in profile.units:
        dated = last_use(unit.parts)
        if dated is not None:
            yield DatedOutput(unit.parts, dated[1], dated[0], unit)


def _absolute_path(value):
    if isinstance(value, str) and "\0" not in value:
        path = Path(value)
        if path.is_absolute():
            return path
    return None


def _build_directory(metadata):
    value = metadata.get("build_directory")
    if value is None or value == "":
        value = metadata.get("target_directory")
    return _absolute_path(value)


def copied_profiles(build):
    """Inventory an explicitly supplied copy, including nested target roots."""
    build = Path(build).resolve(strict=True)
    if build == build.parent:
        raise ValueError("expected a copied Cargo directory")
    pending = [build]
    profiles = []
    while pending:
        directory = pending.pop()
        entries = _entries(directory)
        names = {entry.name for entry in entries}
        if ".fingerprint" in names or ("build" in names and _has_unit_directories(directory)):
            profile = BuildProfile.read(directory, directory, allow_unfingerprinted=True)
            if not profile.known_layout:
                raise ValueError(f"{directory} has an unknown Cargo layout")
            profiles.append(profile)
            continue  # Never search a recognized profile's generated outputs.
        if any(HASHED_LIBRARY.fullmatch(name) for name in names):
            raise ValueError(f"{directory} holds compiled crates but no fingerprints this understands")
        pending.extend(entry for entry in entries if stat.S_ISDIR(entry.lstat().st_mode))
    return tuple(profiles)


def watch_inputs(profile):
    """Return names and absolute paths Cargo was asked to watch."""
    if not profile.known_layout:
        raise ValueError("unknown Cargo profile")
    records = set()
    for dependencies in profile.dependency_lists:
        with dependencies.open("rb") as file:
            for line in file:
                if line.startswith(b"# env-dep:"):
                    name = line[len(b"# env-dep:"):].rstrip(b"\n").split(b"=", 1)[0]
                    records.add(b"env " + name)
    for output in profile.build_script_outputs:
        with output.open("rb") as file:
            for line in file:
                if line.startswith((b"cargo:rerun-if-", b"cargo::rerun-if-")):
                    instruction = line.split(b"rerun-if-", 1)[1].rstrip(b"\r\n")
                    if instruction.startswith(b"env-changed="):
                        records.add(b"env " + instruction[len(b"env-changed="):])
                    elif instruction.startswith(b"changed=/"):
                        records.add(b"path " + instruction[len(b"changed="):])
    if any(b"\0" in record for record in records):
        raise ValueError("invalid build watch input")
    return tuple(sorted(records))


def _print_paths(paths):
    paths = tuple(map(str, paths))
    if any("\n" in path or "\r" in path or "\0" in path for path in paths):
        raise ValueError("unsupported line separator in Cargo path")
    for path in paths:
        print(path)


def _main(arguments):
    match arguments:
        case ["metadata", field]:
            try:
                metadata = json.load(sys.stdin)
            except (json.JSONDecodeError, UnicodeError):
                return 65
            if not isinstance(metadata, dict):
                return 65
            if field == "build":
                path = _build_directory(metadata)
            elif field == "target":
                path = _absolute_path(metadata.get("target_directory"))
            elif field == "workspace":
                path = _absolute_path(metadata.get("workspace_root"))
            else:
                return 2
            if path is None:
                # The gate may proceed when Cargo did not describe a build
                # directory. Failure to run the helper is separate.
                return 65
            _print_paths((path,))
        case ["watch-inputs", profile_name]:
            directories = CargoDirectories.from_metadata(json.load(sys.stdin))
            if not directories:
                return 1
            profile = directories.profile(profile_name, allow_unfingerprinted=True)
            for line in watch_inputs(profile):
                sys.stdout.buffer.write(line + b"\n")
        case ["seed-profiles", root]:
            root = Path(root).absolute()
            profiles = []
            unknown = False
            for profile in _profile_paths(root):
                if _has_fingerprints(profile):
                    profiles.append(profile.relative_to(root))
                elif _entries(profile):
                    unknown = True
            if not profiles and unknown:
                return 2
            _print_paths(profiles)
        case ["seed-probe", root]:
            root = Path(root).absolute()
            profiles = CargoDirectories(root, root).profiles(allow_unfingerprinted=True)
            _print_paths((next((profile.clone_probe for profile in profiles
                                if profile.build_directory.parent == root and profile.clone_probe), ""),))
        case ["seed-parts", profile]:
            profile = BuildProfile.read(profile, profile, allow_unfingerprinted=True)
            if not profile.known_layout:
                return 1
            _print_paths(path.name for path in profile.seed_parts)
        case ["copied-fingerprints", root, packages]:
            profiles = copied_profiles(root)
            if not profiles:
                return 3  # The caller can report that there is nothing to remove.
            local = set(packages.split("|"))
            _print_paths(sorted({unit.package_invalidation_path for profile in profiles
                                 for unit in profile.units if unit.package in local}))
        case _:
            return 2
    return 0


if __name__ == "__main__":
    try:
        sys.exit(_main(sys.argv[1:]))
    except (OSError, ValueError) as error:
        print(f"cargo_build_layout: {error}", file=sys.stderr)
        sys.exit(1)
