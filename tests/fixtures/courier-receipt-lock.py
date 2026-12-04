#!/usr/bin/env python3
"""Release a fixture's receipt DB a fixed time after the first helper lookup."""

import argparse
import contextlib
import ctypes
import os
from pathlib import Path
import select
import sqlite3
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts"))
from fixture_home import open_fixture_write, require_fixture_write_target


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("database", type=Path)
    parser.add_argument("release", type=Path, help="Claude fixture's steered-echo gate")
    parser.add_argument("--hold-ms", type=int, default=90)
    args = parser.parse_args()
    if not 0 < args.hold_ms <= 5000:
        parser.error("--hold-ms must be between 1 and 5000")
    database = require_fixture_write_target("courier receipt database", args.database)
    release = require_fixture_write_target("Claude fixture echo gate", args.release)

    libc = ctypes.CDLL(None, use_errno=True)
    with contextlib.closing(sqlite3.connect(database.as_uri() + "?mode=rw", uri=True)) as db:
        db.execute("BEGIN EXCLUSIVE")
        # Start watching after acquiring the write lock, so our own open cannot
        # start the clock. The recipient hasn't looked up a receipt before.
        watch = libc.inotify_init1(os.O_CLOEXEC)
        if watch < 0:
            raise OSError(ctypes.get_errno(), "inotify_init1")
        try:
            if libc.inotify_add_watch(watch, os.fsencode(database), 0x20) < 0:  # IN_OPEN
                raise OSError(ctypes.get_errno(), "inotify_add_watch")
            with open_fixture_write("Claude fixture echo gate", release, "x"):
                pass
            if not select.select([watch], [], [], 15)[0]:
                raise RuntimeError("the offline helper did not open the receipt database")
            os.read(watch, 4096)
            opened = time.monotonic()
            time.sleep(args.hold_ms / 1000)
            db.rollback()
            print(f"Receipt database released {(time.monotonic() - opened) * 1000:.1f} ms after lookup began.")
        finally:
            os.close(watch)


if __name__ == "__main__":
    main()
