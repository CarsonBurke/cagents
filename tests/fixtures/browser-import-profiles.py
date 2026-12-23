#!/usr/bin/env python3
"""Invented browser profiles for the app's Import browser logins.

Writes a Firefox and a LibreWolf profile under $HOME, which must be a fixture's
(it needs a .cagents-fixture-root above it). Between them they hold 82 sites,
more than one page of the dialog's list, with expired cookies that an import
skips. --unreadable writes only a Zen profile instead, from a schema newer than
the importer reads; --clear only removes every profile written here.

    scripts/native-evidence env /usr/bin/python3 tests/fixtures/browser-import-profiles.py
"""

import argparse
import shutil
import sqlite3
from pathlib import Path

NEVER = 4_000_000_000
LONG_AGO = 1


def fixture_home() -> Path:
    home = Path.home().resolve()
    if not any((parent / ".cagents-fixture-root").is_file() for parent in (home, *home.parents)):
        raise SystemExit(f"{home} is not inside a fixture; set HOME to the fixture's")
    return home


def write_profile(root: Path, name: str, hosts: list[str], version: int = 15) -> None:
    profile = root / "fixture.default"
    profile.mkdir(parents=True, exist_ok=True)
    (root / "profiles.ini").write_text(
        f"[Profile0]\nName={name}\nIsRelative=1\nPath={profile.name}\n"
    )
    database = profile / "cookies.sqlite"
    database.unlink(missing_ok=True)
    with sqlite3.connect(database) as cookies:
        cookies.execute(f"PRAGMA user_version={version}")
        cookies.execute(
            "CREATE TABLE moz_cookies(host TEXT, path TEXT, name TEXT, value TEXT,"
            " isSecure INTEGER, isHttpOnly INTEGER, sameSite INTEGER, expiry INTEGER,"
            " originAttributes TEXT)"
        )
        for host in hosts:
            for cookie, expiry in (("session", NEVER), ("theme", NEVER), ("old", LONG_AGO)):
                cookies.execute(
                    "INSERT INTO moz_cookies VALUES(?, '/', ?, 'fixture', 1, 1, 1, ?, '')",
                    (host, cookie, expiry),
                )
    cookies.close()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--unreadable", action="store_true")
    parser.add_argument("--clear", action="store_true")
    options = parser.parse_args()
    home = fixture_home()
    firefox, librewolf, zen = home / ".mozilla/firefox", home / ".librewolf", home / ".zen"
    for root in (firefox, librewolf, zen):
        shutil.rmtree(root, ignore_errors=True)
    if options.clear:
        return
    if options.unreadable:
        write_profile(zen, "Zen", ["zen.example.test"], version=99)
        return
    write_profile(firefox, "Personal", [f"site-{n:02}.example.test" for n in range(1, 71)])
    write_profile(librewolf, "Work", [f"work-{n:02}.example.test" for n in range(1, 13)])


if __name__ == "__main__":
    main()
