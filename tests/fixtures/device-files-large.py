#!/usr/bin/python3
"""Seed a 20,000-entry folder on the native evidence fixture device."""

import os
from pathlib import Path


def main():
    root = Path(os.environ["CAGENTS_EVIDENCE_FIXTURE"])
    marker = root.parent / ".cagents-fixture-root"
    if root.resolve() != root or marker.is_symlink() or not marker.is_file():
        raise SystemExit("Run inside a marked native evidence fixture.")
    home = root / "devices" / "fixture-device" / "home"
    if home.resolve() != home or not home.is_dir():
        raise SystemExit("The fixture device home is missing or redirected.")

    folder = home / "large-folder"
    folder.mkdir()
    (folder / "subfolder").mkdir()
    (folder / "linked-file.txt").symlink_to("entry-00000.txt")
    for index in range(19_998):
        with (folder / f"entry-{index:05}.txt").open("x") as entry:
            if index in (0, 10_000, 19_997):
                entry.write(f"Fixture file {index}\n")
    print(folder)


if __name__ == "__main__":
    main()
