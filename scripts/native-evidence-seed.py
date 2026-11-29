#!/usr/bin/python3
"""Restore a native fixture without replacing shared files or directories."""
from collections import Counter
from pathlib import Path
import os
import stat
import subprocess
import sys

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parent))
from fixture_home import require_fixture_home  # noqa: E402


def fixture_entries(fixture: Path):
    pending = [fixture]
    while pending:
        with os.scandir(pending.pop()) as entries:
            for entry in entries:
                path = Path(entry.path)
                info = entry.stat(follow_symlinks=False)
                if stat.S_ISDIR(info.st_mode):
                    pending.append(path)
                else:
                    yield path, info


def plan_restore(seed: Path, fixture: Path):
    link_counts = Counter()
    linked_entries = {}
    writable_modes = {}
    for target, previous in fixture_entries(fixture):
        inode = (previous.st_dev, previous.st_ino)
        if previous.st_nlink > 1:
            link_counts[inode] += 1
            linked_entries[inode] = (target, previous.st_nlink)

        if (not stat.S_ISREG(previous.st_mode) or previous.st_mode & stat.S_IWUSR
                or inode in writable_modes):
            continue
        source = seed / target.relative_to(fixture)
        try:
            source_mode = source.lstat().st_mode
        except FileNotFoundError:
            continue
        if stat.S_ISREG(source_mode):
            writable_modes[inode] = (target, previous, stat.S_IMODE(source_mode))

    # In-place content and metadata changes reach every name of an inode.
    # Count the whole stopped fixture, even entries absent from the seed.
    for inode, (target, expected_links) in linked_entries.items():
        if link_counts[inode] != expected_links:
            raise OSError(f"{target}: hard links reach outside the fixture")
    return writable_modes.values()


def restore(seed: Path, fixture: Path) -> int:
    require_fixture_home("HOME", seed)
    require_fixture_home("HOME", fixture)
    require_fixture_home("HOME", seed / "home")
    require_fixture_home("HOME", fixture / "home")
    writable_modes = plan_restore(seed, fixture)
    changed_modes = []
    result = None
    try:
        # Older rsync versions cannot update an in-place read-only file, even
        # when its owner can change its mode. Keep the file's inode: transcripts
        # and provider homes record identities, so replacing them is not a reset.
        for target, previous, source_mode in writable_modes:
            changed_modes.append((target, previous, source_mode))
            target.chmod(stat.S_IMODE(previous.st_mode) | stat.S_IWUSR)
        result = subprocess.run([
            "rsync", "-aH", "--inplace", "--delete", "--force", "--",
            str(seed) + "/", str(fixture) + "/",
        ]).returncode
        return result
    finally:
        for target, previous, source_mode in changed_modes:
            try:
                current = target.lstat()
            except FileNotFoundError:
                continue
            if (current.st_dev, current.st_ino) == (previous.st_dev, previous.st_ino):
                mode = source_mode if result == 0 else stat.S_IMODE(previous.st_mode)
                if stat.S_IMODE(current.st_mode) != mode:
                    target.chmod(mode)


if __name__ == "__main__":
    try:
        raise SystemExit(restore(Path(sys.argv[1]), Path(sys.argv[2])))
    except OSError as error:
        print(f"could not restore fixture seed: {error}", file=sys.stderr)
        raise SystemExit(1)
