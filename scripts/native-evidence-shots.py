#!/usr/bin/python3
"""Deliver new captures into a native-evidence task without losing edits made there.

  native-evidence-shots.py deliver TASK INCOMING
  native-evidence-shots.py set-aside TASK
  native-evidence-shots.py describe TASK [NAME...]

Each file under INCOMING is a capture: a new `shot`, or one brought back from
the build host. The tool's own copy of every capture goes to TASK/raw/, and
TASK/shots/ is the person's: a capture replaces a shot there only while that
shot is missing or still exactly what the tool last delivered. A shot changed
since, such as one with an address masked out, is kept, and a new capture
waits in raw/ beside it, which is reported once. Content decides, not
modification times, which a copy or archive can carry along unchanged.

`set-aside` moves an earlier run's captures to TASK/earlier/, so that a new run
starts with none of them; a shot changed since stays where it is, whatever its
age. `describe` says which pictures in TASK/shots/ are the captures NAMEd, those
a run took, and which were there before it.

Exit status 0 even when a shot was kept, which is reported on standard error;
1 when a file could not be written.
"""

import filecmp
import os
from pathlib import Path
import sys
import tempfile
import time


def same(first: Path, second: Path) -> bool:
    return first.is_file() and second.is_file() and filecmp.cmp(first, second, shallow=False)


def install(source: Path, target: Path) -> None:
    """Replaces target with a copy of source at once, so a reader never sees
    half a file."""
    target.parent.mkdir(parents=True, exist_ok=True)
    descriptor, partial = tempfile.mkstemp(prefix=f".{target.name}.", dir=target.parent)
    try:
        with os.fdopen(descriptor, "wb") as out, source.open("rb") as data:
            while chunk := data.read(1 << 20):
                out.write(chunk)
        os.chmod(partial, 0o644)
        os.replace(partial, target)
    except BaseException:
        Path(partial).unlink(missing_ok=True)
        raise


def deliver(task: Path, incoming: Path) -> list[str]:
    """Delivers every capture under incoming; returns the shots kept as they were."""
    kept = []
    for capture in sorted(path for path in incoming.rglob("*") if path.is_file() and not path.is_symlink()):
        relative = capture.relative_to(incoming)
        original, shot = task / "raw" / relative, task / "shots" / relative
        if not shot.is_symlink() and (not shot.exists() or same(shot, original) or same(shot, capture)):
            install(capture, shot)
        elif not same(capture, original):
            # Changed after it was delivered, or present before the tool kept
            # originals and unlike this capture: either way it isn't the
            # tool's to replace. Only a new capture is worth saying so.
            kept.append(str(relative))
        install(capture, original)
    return kept


def set_aside(task: Path) -> None:
    """Moves every capture, and each shot that still is one, to a new directory in earlier/."""
    shots, raw = task / "shots", task / "raw"
    if not raw.is_dir():
        return
    earlier = task / "earlier" / str(time.time_ns())
    earlier.mkdir(parents=True)
    for original in sorted(path for path in raw.rglob("*") if path.is_file()):
        relative = original.relative_to(raw)
        shot = shots / relative
        if not shot.is_symlink() and same(shot, original):
            (earlier / "shots" / relative).parent.mkdir(parents=True, exist_ok=True)
            shot.rename(earlier / "shots" / relative)
    raw.rename(earlier / "raw")


def describe(task: Path, taken: set[str]) -> str:
    shots = task / "shots"
    pictures = sorted(path.name for path in shots.glob("*.webp"))
    # A shot edited before the run is still the earlier capture.
    new = [name for name in pictures if name in taken and same(shots / name, task / "raw" / name)]
    older = [name for name in pictures if name not in new]
    return (f"shots in {shots}; taken by this run: {', '.join(new) or 'none'}"
            + (f"; from before it: {', '.join(older)}" if older else ""))


def main(arguments: list[str]) -> int:
    if len(arguments) == 2 and arguments[0] == "set-aside":
        try:
            set_aside(Path(arguments[1]))
        except OSError as error:
            print(f"native-evidence: could not set the earlier shots aside: {error}", file=sys.stderr)
            return 1
        return 0
    if len(arguments) >= 2 and arguments[0] == "describe":
        print(describe(Path(arguments[1]), set(arguments[2:])))
        return 0
    if len(arguments) != 3 or arguments[0] != "deliver":
        print("\n".join(__doc__.strip().splitlines()[2:5]), file=sys.stderr)
        return 2
    task, incoming = Path(arguments[1]), Path(arguments[2])
    try:
        kept = deliver(task, incoming)
    except OSError as error:
        print(f"native-evidence: could not deliver the captures to {task}: {error}", file=sys.stderr)
        return 1
    for relative in kept:
        print(f"native-evidence: kept {task}/shots/{relative}, which changed after it was delivered; "
              f"the new capture is {task}/raw/{relative}. Copy it over the shot to use it.", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
