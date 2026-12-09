#!/usr/bin/python3
"""Seed a 20,000-entry folder on the native evidence fixture device."""

import os
from pathlib import Path
import sys

sys.dont_write_bytecode = True
# Native evidence can run this source before the checkout that added it is
# built. In that case its installed helper is beside the other fixture tools.
tool_root = (Path(__file__).resolve().parents[2] if "__file__" in globals()
             else Path(os.environ["CAGENTS_EVIDENCE_FIXTURE"]))
sys.path.insert(0, str(tool_root / "scripts"))
from fixture_home import require_fixture_home


def main():
    root = require_fixture_home("CAGENTS_EVIDENCE_FIXTURE")
    home = root / "devices" / "fixture-device" / "home"
    if require_fixture_home("fixture device home", home) != home or not home.is_dir():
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
