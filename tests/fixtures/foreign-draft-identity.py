#!/usr/bin/python3
"""Make storage refuse to start one draft of a native-evidence window.

Run it while the app window is open, a few seconds after typing the draft:
    scripts/native-evidence env python3 tests/fixtures/foreign-draft-identity.py TEXT

It finds the open chat whose saved draft contains TEXT and gives its pane
another, made-up conversation identity in the window's store. The window
still holds the identity it had, so pressing Send in that pane is refused:
storage won't replace an identity it doesn't hold. Every later Send there is
refused too, while the window's other panes save as before.

It edits only the fixture's development store, which it finds under
XDG_DATA_HOME, and refuses anywhere else.
"""
import glob
import json
import os
from pathlib import Path
import sqlite3
import sys
import uuid

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts"))
from fixture_home import require_fixture_home


def main():
    if len(sys.argv) != 2 or not sys.argv[1]:
        sys.exit(__doc__)
    text = sys.argv[1]
    if not os.environ.get("CAGENTS_EVIDENCE_FIXTURE"):
        sys.exit("Run this through scripts/native-evidence env, in a fixture.")
    fixture = require_fixture_home("CAGENTS_EVIDENCE_FIXTURE")
    data = require_fixture_home("XDG_DATA_HOME")
    stores = glob.glob(
        os.path.join(data, "cagents-development*", "sessions.sqlite3")
    )
    if len(stores) != 1:
        sys.exit(f"Expected one development store, found {stores}")
    database = require_fixture_home("workspace database", stores[0])
    if not database.is_relative_to(fixture):
        sys.exit(f"{database} is outside the fixture {fixture}")
    # The window writes this store too, so the read and the write are one
    # transaction that waits its turn.
    db = sqlite3.connect(database, timeout=10, isolation_level=None)
    db.execute("BEGIN IMMEDIATE")
    drafts = [
        card
        for (value,) in db.execute(
            "SELECT value FROM metadata "
            "WHERE key LIKE 'workspace:%:navigation:chat_drafts'"
        )
        for card, draft in json.loads(value).items()
        if text in draft
    ]
    if len(drafts) != 1:
        sys.exit(f"Expected one saved draft with {text!r}, found {len(drafts)}")
    card = drafts[0]
    row = db.execute(
        "SELECT content_json FROM cards "
        "WHERE card_id = ? AND kind_tag = 'chat' AND existence_json = '\"open\"'",
        (card,),
    ).fetchone()
    if row is None:
        sys.exit("That draft's pane is not an open chat")
    session = json.loads(row[0])
    session["id"] = str(uuid.uuid4())
    db.execute(
        "UPDATE cards SET content_json = ?, content_hash = NULL WHERE card_id = ?",
        (json.dumps(session), card),
    )
    db.execute("COMMIT")
    print(json.dumps({"pane": card, "stored": session["id"]}))


main()
