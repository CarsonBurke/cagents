#!/usr/bin/python3
"""Give a native-evidence fixture a project with six hundred open issues.

Run it in a session's fixture, before the project is opened:
    scripts/native-evidence env python3 -I tests/fixtures/attach-issues.py

It makes projects/atlas, a repository whose remote is octo-org/atlas, and seeds
the offline forge with its issues, #641 to #1244, newest first, and with the
open pull requests that take six of them. #97 and #98 are closed. It prints the
project's path. Running it again changes nothing in Git and rewrites the seeds.
Everything in it is invented; nothing here reaches the network or a real
provider home.
"""
import itertools
import json
import os
from pathlib import Path
import subprocess
import sys

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts"))
from fixture_home import require_fixture_home

REMOTE = "https://github.com/octo-org/atlas"
OPEN = range(1244, 640, -1)
CLOSED = (98, 97)
AT = "2026-11-04T09:30:00Z"

# The pull request that takes each issue, and whose it is.
TAKEN = {1243: (1301, "ada-example"), 1241: (1302, "grace-example"), 1236: (1303, "ada-example"),
         1230: (1304, "lin-example"), 1198: (1305, "grace-example"), 1012: (1306, "lin-example")}

FAULTS = [
    ("loses the last edit", ["bug"]),
    ("is slow with ten thousand rows", ["performance"]),
    ("can't be reached with the keyboard", ["accessibility"]),
    ("shows the wrong time zone", ["bug"]),
    ("stays empty after signing in again", ["bug"]),
    ("has no way to undo", ["enhancement"]),
    ("cuts long names short", ["design"]),
    ("fails without saying why", ["bug"]),
    ("forgets its settings after an update", ["regression"]),
    ("should remember the last choice", ["enhancement"]),
]
PLACES = [
    "Search on the map", "The route planner", "Exporting to CSV", "The layer list",
    "Importing a track", "The printed map", "Offline tiles", "The share dialog",
    "The elevation profile", "Saved places", "The measuring tool", "Import from a GPS device",
    "The legend", "Dark mode", "The comments panel", "Notifications", "The account page",
    "Two-factor sign-in", "The admin report", "Bulk edit", "The coordinate field",
    "Drag and drop", "The timeline", "Clustering", "The heat map", "The API's paging",
    "Webhooks", "The command line tool", "The mobile menu", "The welcome tour",
    "Printing in landscape", "The trash", "Tags", "Favorites", "The status bar", "Zoom to fit",
    "The tile cache", "Projections", "The undo history", "The activity feed", "Team invitations",
    "Embedded maps", "The style editor", "Attachments", "The geocoder", "Custom icons",
    "The changelog page", "Language settings", "The backup job", "Polygon editing",
    "Snapping to roads", "The satellite layer", "Weather overlays", "The print queue",
    "Billing history", "The usage chart", "Plugin updates", "Session expiry", "The help panel",
    "Map bookmarks", "The attribution line",
]

GIT_ENVIRONMENT = {
    "GIT_CONFIG_GLOBAL": "/dev/null",
    "GIT_CONFIG_NOSYSTEM": "1",
    "GIT_AUTHOR_NAME": "Fixture",
    "GIT_AUTHOR_EMAIL": "fixture@example.invalid",
    "GIT_COMMITTER_NAME": "Fixture",
    "GIT_COMMITTER_EMAIL": "fixture@example.invalid",
}


def fail(message):
    print(f"attach-issues: {message}", file=sys.stderr)
    raise SystemExit(2)


def git(directory, *arguments):
    subprocess.run(["git", "-C", str(directory), *arguments], check=True,
                   env={**os.environ, **GIT_ENVIRONMENT}, stdout=subprocess.DEVNULL)


def make_project(project):
    if (project / ".git").exists():
        return
    project.mkdir(parents=True)
    git(project, "init", "--quiet", "--initial-branch=main")
    (project / "README.md").write_text("# atlas\n")
    git(project, "add", "README.md")
    git(project, "commit", "--quiet", "--message", "Initial commit")
    git(project, "remote", "add", "origin", REMOTE)


def issues():
    # Neighbors differ in both halves of the title.
    titles = itertools.cycle((f"{place} {FAULTS[(row + turn) % len(FAULTS)][0]}",
                              FAULTS[(row + turn) % len(FAULTS)][1])
                             for turn in range(len(FAULTS)) for row, place in enumerate(PLACES))
    for number, (title, labels) in zip((*OPEN, *CLOSED), titles):
        issue = {"number": number, "title": title, "labels": labels, "updatedAt": AT,
                 "url": f"{REMOTE}/issues/{number}", "author": {"login": "octocat"},
                 "state": "CLOSED" if number in CLOSED else "OPEN"}
        if number in TAKEN:
            issue["fixtureTakenBy"] = TAKEN[number][0]
        yield issue


def pull_request(issue, number, author):
    """A seed in the shape `gh pr list --json` prints; see fixture-gh.sh."""
    return {"id": f"PR_atlas{number}", "number": number, "title": f"Fix #{issue}",
            "body": f"Closes #{issue}", "state": "OPEN", "isDraft": False,
            "headRefName": f"fix/{issue}", "headRefOid": f"{number:040x}", "baseRefName": "main",
            "headRepositoryOwner": {"login": "octo-org"}, "headRepository": {"name": "atlas"},
            "author": {"login": author}, "createdAt": AT, "updatedAt": AT,
            "url": f"{REMOTE}/pull/{number}", "labels": [], "mergeable": "MERGEABLE",
            "mergeStateStatus": "CLEAN", "reviewDecision": None, "statusCheckRollup": [],
            "additions": 40, "deletions": 12, "changedFiles": 4}


def write(path, value):
    """Whole or not at all: the forge reads it on every call."""
    partial = path.with_name(path.name + ".next")
    require_fixture_home("fixture output", partial).write_text(json.dumps(value, indent=1) + "\n")
    partial.replace(path)


def main():
    if len(sys.argv) > 1:
        fail(f"takes no arguments; run it as: scripts/native-evidence env python3 -I {sys.argv[0]}")
    fixture = os.environ.get("CAGENTS_EVIDENCE_FIXTURE")
    if not fixture:
        fail("run it in a native-evidence fixture: scripts/native-evidence env python3 -I " + sys.argv[0])
    fixture = require_fixture_home("CAGENTS_EVIDENCE_FIXTURE", fixture)
    home = fixture / "home"
    # Never write forge files except inside an evidence fixture's HOME.
    if not ((fixture / "bin").is_dir() and Path.home().resolve() == home):
        fail(f"{fixture} is not a native-evidence fixture whose HOME is this one; start a session first")
    project = require_fixture_home("fixture repository", fixture / "projects" / "atlas")
    make_project(project)
    config = require_fixture_home("XDG_CONFIG_HOME", home / ".config")
    config.mkdir(exist_ok=True)
    require_fixture_home("fixture forge", config / "fixture-forge").touch()
    write(config / "fixture-forge-issues.json", list(issues()))
    write(config / "fixture-forge-prs.json",
          [pull_request(issue, *taken) for issue, taken in TAKEN.items()])
    print(project)


if __name__ == "__main__":
    main()
