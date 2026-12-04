"""Btrfs metadata and device headroom for builds and optional extent sharing."""

from contextlib import contextmanager
from dataclasses import dataclass
import fcntl
import os
from pathlib import Path
import re
import struct
import sys
import uuid


GIB = 2**30
# _IOR(BTRFS_IOCTL_MAGIC, 31, struct btrfs_ioctl_fs_info_args).
FS_INFO = (2 << 30) | (1024 << 16) | (0x94 << 8) | 31
# _IOWR(BTRFS_IOCTL_MAGIC, 30, struct btrfs_ioctl_dev_info_args).
DEV_INFO = (3 << 30) | (4096 << 16) | (0x94 << 8) | 30


@dataclass(frozen=True)
class Headroom:
    total: int
    available: int
    unallocated: int
    chunk: int
    logical_chunk: int
    separate_metadata: bool = True

    @property
    def critical(self):
        relative = self.total // 20 if self.separate_metadata else 0
        return self.available < max(GIB, relative)

    @property
    def pressured(self):
        relative = self.total // 10 if self.separate_metadata else 0
        return self.available < max(2 * GIB, relative)

    @property
    def can_share_extents(self):
        return self.separate_metadata and not self.pressured and self.unallocated >= max(2 * GIB, self.chunk)

    def with_growth(self):
        """Budget complete chunks for ordinary builds, leaving one free."""
        chunks = max(0, self.unallocated // self.chunk - 1) if self.chunk else 0
        return Headroom(self.total, self.available + chunks * self.logical_chunk,
                        self.unallocated, self.chunk, self.logical_chunk, self.separate_metadata)


def is_btrfs(path, mountinfo=Path("/proc/self/mountinfo")):
    """Use the most specific mount, including bind mounts of subvolumes."""
    if sys.platform != "linux":
        return False
    path = os.fsencode(Path(path).resolve())
    selected = (0, b"")
    with mountinfo.open("rb") as mounts:
        for line in mounts:
            left, right = line.split(b" - ", 1)
            mount = re.sub(rb"\\([0-7]{3})", lambda match: bytes([int(match[1], 8)]),
                           left.split()[4]).rstrip(b"/")
            if len(mount) >= selected[0] and (path == mount or path.startswith(mount + b"/")):
                selected = len(mount), right.split()[0]
    if not selected[1]:
        raise ValueError("build directory has no mount")
    return selected[1] == b"btrfs"


def filesystem_info(path, sysfs=Path("/sys/fs/btrfs")):
    descriptor = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC)
    try:
        info = fcntl.ioctl(descriptor, FS_INFO, bytes(1024))
    finally:
        os.close(descriptor)
    return sysfs / str(uuid.UUID(bytes=info[16:32]))


def unallocated_device_bytes(path, filesystem):
    devices = list((filesystem / "devinfo").iterdir())
    # The aggregate cannot establish that a multi-device profile has
    # an unallocated chunk on each device it needs.
    if len(devices) != 1 or counter(devices[0] / "missing") or not counter(devices[0] / "writeable"):
        return 0
    argument = bytearray(4096)
    struct.pack_into("=Q", argument, 0, int(devices[0].name))
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC)
    try:
        fcntl.ioctl(fd, DEV_INFO, argument, True)
    finally:
        os.close(fd)
    allocated, total = struct.unpack_from("=QQ", argument, 24)
    return max(0, total - allocated)


def counter(path):
    value = int(path.read_bytes())
    if value < 0:
        raise ValueError(f"negative Btrfs counter at {path}")
    return value


def read_headroom(filesystem, path=None):
    allocation = filesystem / "allocation"
    metadata = allocation / "metadata"
    if not metadata.is_dir():
        metadata = allocation / "mixed"
    total = counter(metadata / "total_bytes")
    taken = sum(counter(metadata / field) for field in (
        "bytes_used", "bytes_reserved", "bytes_pinned", "bytes_may_use",
        "bytes_readonly", "bytes_zone_unusable",
    ))
    if not total:
        raise ValueError("empty Btrfs metadata allocation")
    chunk = physical_chunk = unallocated = 0
    try:
        chunk = counter(metadata / "chunk_size")
        disk_metadata = counter(metadata / "disk_total")
        if path is not None and disk_metadata >= total and chunk:
            physical_chunk = (chunk * disk_metadata + total - 1) // total
            unallocated = unallocated_device_bytes(path, filesystem)
    except (OSError, ValueError):
        pass
    separate = metadata.name == "metadata"
    return Headroom(total, total - taken, unallocated, physical_chunk, chunk, separate)


class Space:
    """Select the filesystem once, then read current headroom as needed."""

    def __init__(self, path):
        self.path = path
        self.filesystem = None
        self.unknown = False
        try:
            if is_btrfs(path):
                self.filesystem = filesystem_info(path)
        except (OSError, ValueError, IndexError):
            self.unknown = True

    def headroom(self, *, device=True):
        path = self.path if device else None
        return read_headroom(self.filesystem, path) if self.filesystem is not None else None

    def levels(self):
        """Metadata status for the ordinary disk guard and trimmer."""
        try:
            if not self.unknown:
                headroom = self.headroom(device=False)
                if headroom is None:
                    return "ok", ""
                # A new filesystem can grow its initially small metadata
                # pool. Optional extent sharing still needs existing room.
                effective = self.headroom().with_growth() if headroom.pressured else headroom
                level = "critical" if effective.critical else "pressure" if effective.pressured else "ok"
                return level, f"{headroom.available / GIB:.2f} GiB Btrfs metadata available"
        except (OSError, ValueError):
            pass
        return "critical", "Btrfs metadata headroom could not be verified"

    def can_share_extents(self):
        try:
            headroom = self.headroom()
            return headroom is not None and headroom.can_share_extents
        except (OSError, ValueError):
            return False

    @contextmanager
    def extent_writer(self):
        """Serialize optional CoW work per filesystem and check its pressure."""
        if not self.can_share_extents():
            yield False
            return
        path = Path(f"/run/user/{os.getuid()}/cagents-btrfs-{self.filesystem.name}.lock")
        try:
            lock = os.open(path, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | os.O_CLOEXEC, 0o600)
        except OSError:
            yield False
            return
        try:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except OSError:
                yield False
                return
            yield self.can_share_extents()
        finally:
            os.close(lock)


if __name__ == "__main__":
    print(*Space(sys.argv[1]).levels())
