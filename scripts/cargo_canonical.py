"""Stable source and target paths for Cargo inside one offload slot."""

import contextlib
import fcntl
import hashlib
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import tempfile
import time

from btrfs_build_space import Space


LAYOUT = "canonical-v1"
TARGET = Path("src/target") / (".cagents-" + LAYOUT)
BASELINE = "canonical-main.json"
SNAPSHOT = "canonical-main"
SNAPSHOT_INTERVAL_NS = 15 * 60 * 10**9


def rebase(value, source, destination):
    if value == source:
        return destination
    if value.startswith(source + "/"):
        return destination + value[len(source):]
    return value


class Namespace:
    def __init__(self, slot, temporary, alias, bwrap):
        self.slot = Path(slot).resolve()
        self.target = self.slot / TARGET
        self.temporary = Path(temporary)
        self.alias = Path(alias)
        self.bwrap = bwrap
        self.mounts = [
            (str(self.target), str(self.alias / "target")),
            (str(self.temporary), str(self.alias / "s")),
            (str(self.slot), str(self.alias)),
        ]

    @classmethod
    def prepare(cls, slot, temporary, *, tests=False):
        bwrap = shutil.which("bwrap")
        if bwrap is None:
            return None
        alias = Path(f"/run/user/{os.getuid()}/cb1")
        if tests and len(os.fsencode(alias / "s")) > 28:
            return None
        namespace = cls(slot, temporary, alias, bwrap)
        try:
            alias.mkdir(mode=0o700, exist_ok=True)
            status = alias.lstat()
            if not stat.S_ISDIR(status.st_mode) or status.st_uid != os.getuid() or status.st_mode & 0o077:
                return None
            # Create mount points in the slot, never outside the lease.
            if (namespace.slot / "src/target").is_symlink() or namespace.target.is_symlink():
                return None
            namespace.target.mkdir(parents=True, exist_ok=True)
            for name in ("target", "s"):
                (namespace.slot / name).mkdir(mode=0o700, exist_ok=True)
            if any(path.is_symlink() or not path.is_dir() for path in
                   (namespace.target, namespace.slot / "src/target",
                    namespace.slot / "target", namespace.slot / "s")):
                return None
            probe = subprocess.run(namespace.command(["/bin/sh", "-c", ": >/dev/null"],
                                                     namespace.slot / "src"),
                                   stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                   stderr=subprocess.DEVNULL, timeout=5)
            return namespace if probe.returncode == 0 else None
        except (OSError, subprocess.SubprocessError):
            return None

    def virtual(self, value):
        for physical, alias in self.mounts:
            translated = rebase(value, physical, alias)
            if translated != value:
                return translated
        return value

    def physical(self, value):
        for physical, alias in self.mounts:
            translated = rebase(value, alias, physical)
            if translated != value:
                return translated
        return value

    def option(self, value):
        translated = self.virtual(value)
        if translated != value:
            return translated
        name, separator, argument = value.partition("=")
        return name + separator + self.virtual(argument) if separator else value

    def command(self, arguments, cwd):
        alias = self.alias
        return [self.bwrap, "--bind", "/", "/", "--dev-bind", "/dev", "/dev",
                "--bind", str(self.slot), str(alias),
                "--bind", str(self.target), str(alias / "target"),
                "--bind", str(self.temporary), str(alias / "s"),
                "--chdir", self.virtual(str(cwd)), "--",
                *(self.option(arg) for arg in arguments)]

    def environment(self, environment):
        result = {name: self.virtual(value) for name, value in environment.items()}
        result.update(CARGO_TARGET_DIR=str(self.alias / "target"),
                      CARGO_BUILD_BUILD_DIR=str(self.alias / "target"),
                      GIT_CEILING_DIRECTORIES=str(self.alias.parent),
                      CAGENTS_BUILD_CANONICAL_LAYOUT=LAYOUT)
        return result

    def reports(self):
        return [[alias, physical] for physical, alias in self.mounts]


@contextlib.contextmanager
def idle_slot(slot):
    """Keep both a lease and a command from changing a donor during a copy."""
    with contextlib.ExitStack() as locks:
        try:
            for name in ("lock", "running", "trimming"):
                lock = locks.enter_context((slot / name).open("a"))
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            yield False
            return
        yield True


@contextlib.contextmanager
def snapshot_lock(pool, *, write=False):
    """Readers can clone a published target while its original slot builds."""
    with contextlib.ExitStack() as locks:
        try:
            file = locks.enter_context((pool / (SNAPSHOT + ".lock")).open("a"))
            mode = fcntl.LOCK_EX if write else fcntl.LOCK_SH
            fcntl.flock(file, mode | fcntl.LOCK_NB)
        except OSError:
            yield False
            return
        yield True


def manifest(source, digests):
    """Digests and mtimes of the sealed inputs Cargo built."""
    if not digests:
        raise ValueError("no sealed source manifest")
    source = source.resolve()
    names = {os.fsdecode(name): digest for name, digest in digests.items()}
    result = {}
    for name, digest in names.items():
        path = Path(name)
        if path.is_absolute() or ".." in path.parts or not path.parts:
            raise ValueError("invalid source path")
        info = (source / path).lstat()
        if not isinstance(digest, str) or not (stat.S_ISREG(info.st_mode) or stat.S_ISLNK(info.st_mode)):
            raise ValueError("unsupported source")
        if stat.S_ISLNK(info.st_mode):
            try:
                resolved = (source / path).resolve(strict=True)
            except (OSError, RuntimeError) as error:
                raise ValueError("source link does not resolve") from error
            if (not resolved.is_relative_to(source) or resolved.is_relative_to(source / "target")
                    or str(resolved.relative_to(source)) not in names):
                raise ValueError("source link leaves sealed inputs")
        result[name] = [digest, info.st_mtime_ns]
    return result


def configuration(slot):
    checksum = hashlib.sha256()
    cargo_home = Path(os.environ.get("CARGO_HOME") or Path.home() / ".cargo")
    for path in (slot / "src/.cargo/config", slot / "src/.cargo/config.toml",
                 slot / ".cargo/config.toml", cargo_home / "config", cargo_home / "config.toml"):
        try:
            with path.open("rb") as config:
                checksum.update(hashlib.file_digest(config, "sha256").digest())
        except FileNotFoundError:
            checksum.update(b"absent")
    return checksum.hexdigest()


def read_baseline(slot):
    try:
        receipt = slot / BASELINE
        if slot.is_symlink() or not stat.S_ISREG(receipt.lstat().st_mode):
            return {}
        with receipt.open() as record:
            data = json.load(record)
        return data if isinstance(data, dict) else {}
    except (OSError, ValueError):
        return {}


def clear_seed_stages(slot):
    """Reclaim stages left by a copier that lost its connection."""
    for stage in slot.glob("canonical-seed-*"):
        if stage.is_dir() and not stage.is_symlink():
            evict(stage, slot / "evicted")


def publish(slot, sources, lane, previous, *, group=None):
    """Keep the source timestamps associated with this slot's main target."""
    if not lane:
        return
    settings = configuration(slot)
    if previous.get("sources") != sources or previous.get("settings") != settings:
        previous = {}
    lanes = {*previous.get("lanes", ()), lane}
    groups = set(previous.get("groups", ()))
    if group:
        groups.add(group)
    data = {"layout": LAYOUT, "sources": sources, "lanes": sorted(lanes), "groups": sorted(groups),
            "settings": settings, "finished_ns": time.time_ns()}
    write_baseline(slot, data)
    return data


def write_baseline(slot, data):
    with tempfile.NamedTemporaryFile(mode="w", dir=slot, delete=False) as entry:
        try:
            json.dump(data, entry, separators=(",", ":"))
            entry.flush()
            os.replace(entry.name, slot / BASELINE)
        finally:
            Path(entry.name).unlink(missing_ok=True)


def clone_target(source, destination, copy, *, timeout):
    command = ["cp", "-a", "--reflink=always", "--", str(source), str(destination)]
    if copy is not None:
        copy(command, timeout=timeout)
    else:
        subprocess.run(command, stdin=subprocess.DEVNULL, capture_output=True,
                       check=True, timeout=timeout)


def evict(path, directory):
    directory.mkdir(exist_ok=True)
    backup = directory / f"canonical-{time.time_ns()}-{os.getpid()}"
    path.rename(backup)
    return backup


def replace_target(staged, destination, evicted):
    backup = evict(destination, evicted) if destination.exists() else None
    try:
        staged.replace(destination)
    except OSError:
        if backup is not None:
            backup.rename(destination)
        raise


def publish_snapshot(slot, receipt, *, floor, copy):
    """Reflink a completed main target without pinning the writer's slot."""
    if not receipt:
        return False
    btrfs_space = Space(slot.parent)
    with btrfs_space.extent_writer() as writable:
        return writable and publish_with_space(slot, receipt, floor, copy, btrfs_space)


def publish_with_space(slot, receipt, floor, copy, btrfs_space):
    pool = slot.parent
    snapshot = pool / SNAPSHOT
    attempt = pool / (SNAPSHOT + ".attempt")
    with snapshot_lock(pool, write=True) as locked:
        if not locked or snapshot.is_symlink():
            return False
        try:
            if time.time_ns() - attempt.stat().st_mtime_ns < SNAPSHOT_INTERVAL_NS:
                return False
        except FileNotFoundError:
            pass
        space = os.statvfs(pool)
        if space.f_bavail * space.f_frsize < floor:
            return False
        attempt.touch()
        with tempfile.TemporaryDirectory(prefix="canonical-seed-", dir=slot) as scratch:
            staged = Path(scratch) / SNAPSHOT
            target = staged / TARGET
            target.parent.mkdir(parents=True)
            clone_target(slot / TARGET, target, copy, timeout=60)
            write_baseline(staged, receipt)
            space = os.statvfs(pool)
            if space.f_bavail * space.f_frsize < floor or not btrfs_space.can_share_extents():
                return False
            replace_target(staged, snapshot, pool / "evicted")
        return True


def retire_snapshot(pool):
    """Let ordinary disk-floor recovery reclaim the snapshot's extents."""
    snapshot = pool / SNAPSHOT
    with snapshot_lock(pool, write=True) as locked:
        if locked and snapshot.is_dir() and not snapshot.is_symlink():
            evict(snapshot, pool / "evicted")


def compatible(mine, original):
    """A transplant can use Cargo's mtime checks only for the same input set."""
    if mine.keys() != original.keys():
        return False
    for name, (digest, _) in mine.items():
        previous, _ = original[name]
        if digest == previous:
            continue
        path = Path(name)
        if (digest.startswith("l:") or previous.startswith("l:") or path.name in {
                "Cargo.toml", "Cargo.lock", "rust-toolchain", "rust-toolchain.toml", "build.rs",
        } or ".cargo" in path.parts):
            return False
    return True


def restamp(source, mine, original, *, preserve_equal):
    """Match the donor's mtimes for equal bytes and invalidate changed sources."""
    if not compatible(mine, original):
        return False
    for name, (digest, modified) in mine.items():
        previous, donor_time = original[name]
        path = source / name
        status = path.lstat()
        if status.st_mtime_ns != modified:
            raise ValueError("source changed after upload")
        if digest == previous:
            if preserve_equal and modified != donor_time:
                os.utime(path, ns=(status.st_atime_ns, donor_time), follow_symlinks=False)
        else:
            os.utime(path, ns=(status.st_atime_ns, max(modified, time.time_ns())), follow_symlinks=False)
    return True


def seed(slot, sources, lane, *, group=None, replace=False, copy=None, deadline=None):
    """Seed from a published target or a compatible, idle main slot."""
    destination = slot / TARGET
    populated = next(destination.iterdir(), None) is not None
    if not sources or not lane or populated and not replace:
        return None
    finish = time.monotonic() + 60
    if deadline is not None:
        finish = min(finish, deadline)
    space = Space(slot.parent)
    with space.extent_writer() as writable:
        if writable:
            return seed_from_donor(slot, sources, lane, group, populated, copy, finish, space)
    return None


def seed_from_donor(slot, sources, lane, group, populated, copy, finish, space):
    destination = slot / TARGET
    preserve_equal = not populated and all(path.name in (destination.name, "CACHEDIR.TAG", ".cagents-offload-built")
                                           for path in destination.parent.iterdir())
    try:
        settings = configuration(slot)
    except OSError:
        return None
    snapshot = slot.parent / SNAPSHOT
    donors = []
    for donor in (*slot.parent.glob("slot-*"), snapshot):
        if donor == slot or donor.is_symlink() or not donor.is_dir():
            continue
        try:
            receipt = (donor / BASELINE).lstat()
        except OSError:
            continue
        if stat.S_ISREG(receipt.st_mode):
            donors.append((receipt.st_mtime_ns, donor))
    for _, donor in sorted(donors, reverse=True):
        if time.monotonic() >= finish or not space.can_share_extents():
            return None
        lock = snapshot_lock(slot.parent) if donor == snapshot else idle_slot(donor)
        with lock as acquired:
            if not acquired:
                continue
            try:
                receipt = read_baseline(donor)
                previous = receipt.get("sources", {})
                # Never import a target without the complete source membership
                # it compiled against. Cargo may miss a newly added module.
                # An overlapping profile may supply a cold target's dependencies.
                # Replacing a populated target requires the donor's full command.
                matching = lane in receipt.get("lanes", ()) or (
                    not populated and group in receipt.get("groups", ()))
                if (receipt.get("layout") != LAYOUT or receipt.get("settings") != settings
                        or not matching or not compatible(sources, previous)
                        or not 0 < receipt.get("finished_ns", 0) < time.time_ns()
                        or not (donor / TARGET).is_dir()
                        or any((donor / path).is_symlink() for path in (TARGET, *TARGET.parents))):
                    continue
                with tempfile.TemporaryDirectory(prefix="canonical-seed-", dir=slot) as scratch:
                    staged = Path(scratch) / "target"
                    left = finish - time.monotonic()
                    if left <= 0:
                        return None
                    clone_target(donor / TARGET, staged, copy, timeout=left)
                    if not space.can_share_extents():
                        return None
                    if not restamp(slot / "src", sources, previous, preserve_equal=preserve_equal):
                        continue
                    # The receiver's incremental epoch will verify its sessions.
                    replace_target(staged, destination, slot / "evicted")
                return donor.name
            except (OSError, ValueError, TypeError, AttributeError, subprocess.SubprocessError):
                continue
    return None
