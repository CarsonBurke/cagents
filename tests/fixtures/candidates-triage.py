#!/usr/bin/python3
"""Give a native-evidence fixture a Candidates list to triage.

Run it in a session's fixture, with the session's `cagents` on PATH, before
the projects are opened:
    scripts/native-evidence env python3 tests/fixtures/candidates-triage.py

It makes three Git projects, atlas, beacon and comet, under triage/ in the
fixture, each with a github.com remote under octo-org, and seeds the offline
forge with their pull requests. Ages are relative to now, so the list comes
out the same whenever it runs. Between them they hold what a person with many
agents has:

- 54 branches filed with `cagents candidates create`, as the user, each in a
  worktree with one to three commits of its own. A few are then promoted or
  dismissed, and a few keep uncommitted changes, which deleting them would
  discard;
- branches nobody filed: two that attempt the same thing in the same words,
  and one with nothing but uncommitted changes;
- pull requests that pass, fail, wait for review, are approved, need changes
  or are drafts, some whose branch is only on GitHub;
- branches nobody has touched for weeks, `--leftovers` in each project (40);
- what is no candidate: a merged and a closed pull request's worktrees,
  uncommitted changes in atlas's main checkout, and a detached checkout with
  a commit of its own.

It prints the projects' paths and the candidates filed as JSON, for a steps
file to open the projects with `cagents project open`;
`candidates-triage-scene.sh` does that and puts agents to work on some.
Running it again files nothing new: a project that exists is left as it is.

With --cagents PATH it runs that executable instead of `cagents` on PATH.
Nothing here reaches the network or a real provider home.
"""

import sys
from pathlib import Path

sys.dont_write_bytecode = True
for _fixture_parent in Path(__file__).resolve().parents:
    if (_fixture_parent / "scripts/fixture_home.py").is_file():
        sys.path.insert(0, str(_fixture_parent / "scripts"))
        break
from fixture_home import require_fixture_home

import argparse
import hashlib
import json
import os
import re
import subprocess
import time
import uuid

MINUTE = 60
HOUR = 60 * MINUTE
DAY = 24 * HOUR
NOW = int(time.time())
# Projects' remotes, and the pull requests' links, are under this owner.
OWNER = "octo-org"

GIT_ENVIRONMENT = {
    "GIT_CONFIG_GLOBAL": "/dev/null",
    "GIT_CONFIG_NOSYSTEM": "1",
    "GIT_AUTHOR_NAME": "Fixture",
    "GIT_AUTHOR_EMAIL": "fixture@example.invalid",
    "GIT_COMMITTER_NAME": "Fixture",
    "GIT_COMMITTER_EMAIL": "fixture@example.invalid",
}

# Each project's candidates, as an agent working through a backlog would file
# them: some attempt the same task, as sibling attempts do.
PROJECTS = {
    "atlas": [
        "Cache tile lookups by zoom level",
        "Stream large map exports instead of buffering",
        "Retry geocoder calls with jitter",
        "Retry geocoder calls with a shared budget",
        "Drop the unused projection shim",
        "Validate bounding boxes at the API edge",
        "Name the tile workers in traces",
        "Fix the off-by-one in tile row paging",
        "Precompute the antimeridian split",
        "Move style parsing off the request thread",
        "Document the tile cache's eviction policy",
        "Bound the label collision search",
        "Fix flicker when panning across tile seams",
        "Report geocoder latency per region",
        "Replace the hand-rolled LRU with the shared one",
        "Pin the projection library to a patched release",
        "Skip empty layers when composing tiles",
        "Fix the stale-while-revalidate header on tiles",
        "Add a test for polar tile coordinates",
        "Parallelize the overview pyramid build",
    ],
    "beacon": [
        "Batch outgoing webhooks per tenant",
        "Back off webhook retries exponentially",
        "Back off webhook retries with a cap",
        "Sign webhook payloads with rotating keys",
        "Expire idempotency keys after a day",
        "Show delivery attempts on the event page",
        "Fix the duplicate send after a timeout",
        "Move the dead-letter sweep to a schedule",
        "Rate-limit test deliveries from the dashboard",
        "Record the response body on failed deliveries",
        "Truncate oversized payload previews",
        "Fix the timezone in delivery timestamps",
        "Add a replay button for failed events",
        "Split the delivery worker by priority",
        "Drop the legacy XML payload format",
        "Validate endpoint URLs before saving",
        "Explain signature failures in the log",
        "Count deliveries per endpoint per hour",
    ],
    "comet": [
        "Speed up the search index rebuild",
        "Highlight matched terms in results",
        "Fix ranking ties for identical scores",
        "Stem queries in German and Dutch",
        "Paginate results with a stable cursor",
        "Cache facet counts per query",
        "Debounce search-as-you-type requests",
        "Fix the empty state when filters exclude everything",
        "Log slow queries with their plan",
        "Boost recent documents in ranking",
        "Boost recent documents with a decay curve",
        "Remove the deprecated fuzzy flag",
        "Index document titles separately",
        "Fix crash on queries with only stop words",
        "Show the query's spelling suggestion",
        "Warm the index after deploys",
    ],
}

# Candidates that already went one way or the other, by title: promoted to
# the pull request with this number, or dismissed.
PROMOTED = {
    "Drop the unused projection shim": 52,
    "Expire idempotency keys after a day": 61,
    "Remove the deprecated fuzzy flag": 73,
}
DISMISSED = {
    "Retry geocoder calls with jitter",
    "Back off webhook retries exponentially",
    "Boost recent documents in ranking",
}
# Worktrees left with work that isn't committed.
DIRTY = {
    "Bound the label collision search",
    "Fix the duplicate send after a timeout",
    "Stem queries in German and Dutch",
}

# Branches nobody filed, by project: the branch, its commits' subjects oldest
# first, how long ago it was last touched, and how many files it leaves
# uncommitted. Two attempts at one task share its words.
UNFILED = {
    "atlas": [
        ("fix/seam-rounding", ["Round tile seams to whole pixels"], 35 * MINUTE, 0),
        ("perf/label-cache-a", ["Cache label layouts between frames"], 9 * HOUR, 0),
        ("perf/label-cache-b", ["Cache label layouts between frames", "Drop layouts off screen"],
         10 * HOUR, 0),
    ],
    "beacon": [
        ("feat/endpoint-health", ["Show each endpoint's recent failures", "Count timeouts as failures"],
         4 * HOUR, 0),
        ("fix/utf8-headers", ["Keep non-ASCII header values intact"], 2 * DAY, 0),
    ],
    "comet": [
        ("spike/synonyms", [], 3 * HOUR, 2),
        ("feat/saved-searches", ["Let people save a search"], 30 * HOUR, 0),
    ],
}

# Pull requests, by project: the number, the title, the branch, or None for
# the promoted candidate's own, how long ago it was updated, and what sets it
# apart from an open one whose checks passed. `here` is False for a branch
# only GitHub has.
PULL_REQUESTS = {
    "atlas": [
        (52, "Drop the unused projection shim", None, 5 * HOUR, {"review": "APPROVED"}),
        (48, "Serve vector tiles beside raster ones", "feat/vector-tiles", 2 * HOUR,
         {"checks": "running", "lines": (612, 88)}),
        (50, "Load projections the first time a map needs them", "perf/lazy-projections", 26 * HOUR,
         {"here": False, "review": "APPROVED", "lines": (143, 61)}),
        (44, "Rewrite the style parser as a state machine", "refactor/style-parser", 3 * DAY,
         {"draft": True, "checks": None, "lines": (1840, 932)}),
        (39, "Cache geocoder misses for a minute", "fix/geocoder-misses", 4 * DAY, {"state": "MERGED"}),
    ],
    "beacon": [
        (61, "Expire idempotency keys after a day", None, 2 * DAY, {"state": "MERGED"}),
        (58, "Group deliveries by endpoint on the dashboard", "feat/delivery-groups", 6 * HOUR,
         {"review": "CHANGES_REQUESTED", "lines": (204, 57)}),
        (60, "Page through delivery history with a cursor", "feat/history-cursor", 2 * DAY,
         {"here": False, "lines": (97, 12)}),
        (55, "Try a second queue for large payloads", "spike/large-queue", 3 * DAY, {"state": "CLOSED"}),
    ],
    "comet": [
        (73, "Remove the deprecated fuzzy flag", None, 7 * HOUR, {"checks": "failed"}),
        (70, "Explain why a result ranked where it did", "feat/rank-explainer", 28 * HOUR,
         {"review": "REVIEW_REQUIRED", "lines": (310, 24)}),
        (66, "Support quoted phrases in queries", "feat/quoted-phrases", 24 * DAY, {"lines": (420, 35)}),
    ],
}

# Work nobody has touched for between two weeks and four months, a verb and a
# subject to a branch.
OLD_VERBS = ("Rework", "Tidy", "Spike", "Speed up", "Split", "Rename", "Document", "Simplify", "Test",
             "Instrument")
OLD_SUBJECTS = {
    "atlas": ("the tile store", "the style loader", "print layouts", "the elevation reader",
              "the region index", "tile signing"),
    "beacon": ("the event schema", "delivery receipts", "the tenant importer", "endpoint secrets",
               "the retry table", "usage emails"),
    "comet": ("the tokenizer", "ranking tests", "query parsing", "the crawler", "result snippets",
              "the admin page"),
}


def fail(message):
    print(message, file=sys.stderr)
    sys.exit(1)


def git(directory, *arguments, at=NOW):
    date = f"@{int(at)} +0000"
    environment = {**os.environ, **GIT_ENVIRONMENT, "GIT_AUTHOR_DATE": date, "GIT_COMMITTER_DATE": date}
    return subprocess.run(["git", "-C", str(directory), *arguments], env=environment,
                          check=True, capture_output=True, text=True).stdout.strip()


def slug(title):
    return re.sub(r"[^a-z0-9]+", "-", title.lower()).strip("-")[:40].rstrip("-")


def lines(seed, count):
    return "".join(f"pub const STEP_{seed}_{index}: u32 = {index};\n" for index in range(count))


def commit(directory, name, content, message, at):
    path = directory / name
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content)
    git(directory, "add", "--", name)
    git(directory, "commit", "--quiet", "--message", message, at=at)


def change(directory, names, at):
    """Leaves these files changed and uncommitted, as of `at`."""
    for name in names:
        path = directory / name
        path.write_text((path.read_text() if path.exists() else "") + "// unfinished\n")
        os.utime(path, (at, at))


def branch(project, name, commits, at, size=12, uncommitted=(), folder=None):
    """A worktree on a branch of its own, its last commit made `at` and the
    ones before it an hour apart. Returns where it is."""
    folder = folder or slug(name)
    worktree = project / ".worktrees" / folder
    git(project, "worktree", "add", "--quiet", "-b", name, str(worktree), "main")
    for index, message in enumerate(commits):
        commit(worktree, f"src/{folder.replace('-', '_')}_{index}.rs", lines(index, size + 5 * index),
               message, at - HOUR * (len(commits) - 1 - index))
    change(worktree, uncommitted, at)
    return worktree


def prepare(project, titles, leftovers):
    """The project with every branch it has. Returns each filed title with its
    worktree."""
    name = project.name
    project.mkdir(parents=True)
    git(project, "init", "--quiet", "--initial-branch=main")
    # As the app does for its own managed worktrees.
    with (project / ".git" / "info" / "exclude").open("a") as file:
        file.write(".worktrees/\n")
    (project / "src").mkdir()
    (project / "src" / "lib.rs").write_text("pub mod core;\n")
    (project / "src" / "core.rs").write_text(lines("CORE", 12))
    git(project, "add", ".")
    git(project, "commit", "--quiet", "--message", f"Start {name}", at=NOW - 200 * DAY)
    git(project, "remote", "add", "origin", f"https://github.com/{OWNER}/{name}")
    git(project, "update-ref", "refs/remotes/origin/main", "main")
    filed = []
    for index, title in enumerate(titles):
        commits = [title if step == 0 else f"{title}: follow-up {step}" for step in range(1 + index % 3)]
        filed.append((title, branch(
            # Spread over six days, so none is a leftover.
            project, f"feat/{slug(title)}", commits, NOW - 50 * MINUTE - index * (6 * DAY // len(titles)),
            size=3 + (index * 7) % 40, uncommitted=["src/core.rs"] if title in DIRTY else [],
            folder=slug(title))))
    for unfiled, commits, age, uncommitted in UNFILED[name]:
        branch(project, unfiled, commits, NOW - age,
               uncommitted=[f"src/{slug(unfiled).replace('-', '_')}_{index}.rs" for index in range(uncommitted)])
    for _, title, head, age, how in PULL_REQUESTS[name]:
        if head and how.get("here", True):
            branch(project, head, [title], NOW - age, size=30)
    old = [f"{verb} {subject}" for verb in OLD_VERBS for subject in OLD_SUBJECTS[name]]
    for index, title in enumerate(old[:leftovers]):
        branch(project, f"old/{slug(title)}", [title], NOW - (14 + index * 105 // leftovers) * DAY)
    if name == "atlas":
        # No candidates: the main checkout's own unsaved changes, and a commit
        # no branch holds.
        change(project, ["src/core.rs"], NOW - HOUR)
        detached = project / ".worktrees" / "bisect-labels"
        git(project, "worktree", "add", "--quiet", "--detach", str(detached), "main")
        commit(detached, "src/bisect.rs", lines("BISECT", 4), "Try halving the label pass", NOW - 5 * HOUR)
    return filed


def seed(project, number, title, head, age, how):
    """A pull request in the shape `gh pr list --json` prints; see
    fixture-gh.sh."""
    remote = f"https://github.com/{OWNER}/{project.name}"
    head = head or f"feat/{slug(title)}"
    updated = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(NOW - age))
    additions, deletions = how.get("lines", (36, 9))
    checks = []
    outcome = how.get("checks", "passed")
    if outcome:
        running = outcome == "running"
        checks = [{
            "__typename": "CheckRun", "name": check, "workflowName": "CI",
            "status": "IN_PROGRESS" if running and check == "test" else "COMPLETED",
            "conclusion": "" if running and check == "test" else
                          "FAILURE" if outcome == "failed" and check == "test" else "SUCCESS",
            "startedAt": updated, "completedAt": None if running and check == "test" else updated,
            "detailsUrl": f"{remote}/actions/runs/{number}",
        } for check in ("build", "test")]
    return {
        "id": f"PR_{project.name}{number}", "number": number, "title": title, "body": "",
        "state": how.get("state", "OPEN"), "isDraft": how.get("draft", False), "headRefName": head,
        "headRefOid": git(project, "rev-parse", head) if how.get("here", True) else
                      hashlib.sha1(head.encode()).hexdigest(),
        "baseRefName": "main", "headRepositoryOwner": {"login": OWNER},
        "headRepository": {"name": project.name}, "author": {"login": "fixture"}, "createdAt": updated,
        "updatedAt": updated, "url": f"{remote}/pull/{number}", "labels": [], "mergeable": "MERGEABLE",
        "mergeStateStatus": "CLEAN", "reviewDecision": how.get("review"), "statusCheckRollup": checks,
        "additions": additions, "deletions": deletions, "changedFiles": 3,
    }


def write(path, content):
    """Whole or not at all: the forge reads it on every call."""
    partial = path.with_name(path.name + ".next")
    require_fixture_home("fixture forge", partial).write_text(content)
    partial.replace(path)


def main():
    require_fixture_home("HOME")
    parser = argparse.ArgumentParser(description="Give a native-evidence fixture a Candidates list to triage.")
    parser.add_argument("--cagents", default="cagents", metavar="PATH")
    parser.add_argument("--leftovers", type=int, default=40, metavar="N", choices=range(61),
                        help="branches nobody touched for weeks, in each project")
    arguments = parser.parse_args()
    fixture = os.environ.get("CAGENTS_EVIDENCE_FIXTURE")
    if not fixture:
        fail("run it in a native-evidence fixture: scripts/native-evidence env python3 " + sys.argv[0])
    fixture = Path(fixture).resolve()
    home = fixture / "home"
    if not ((fixture / "bin").is_dir() and Path.home().resolve() == home):
        fail(f"{fixture} is not a native-evidence fixture whose HOME is this one; start a session first")
    root = fixture / "triage"
    root.mkdir(exist_ok=True)
    made = [(root / name, prepare(root / name, titles, arguments.leftovers))
            for name, titles in PROJECTS.items() if not (root / name).exists()]
    # The switch goes on before the projects are opened, or a candidate is
    # filed from one: a failed read while a remote is there makes the app wait
    # before asking again.
    config = require_fixture_home("XDG_CONFIG_HOME", home / ".config")
    config.mkdir(exist_ok=True)
    require_fixture_home("fixture forge", config / "fixture-forge").touch()
    if made:
        write(config / "fixture-forge-prs.json", json.dumps(
            [seed(project, *pull_request) for project, _ in made for pull_request in PULL_REQUESTS[project.name]],
            indent=1) + "\n")
    filed = []
    for project, candidates in made:
        for title, worktree in candidates:
            candidate = str(uuid.uuid5(uuid.NAMESPACE_URL, f"cagents-fixture:{project.name}:{title}"))
            subprocess.run(
                [arguments.cagents, "candidates", "create", title, "--id", candidate,
                 "--directory", str(worktree), "--base-branch", "main", "--description",
                 f"{title}.\n\nFiled from `{worktree.name}` for review."],
                check=True, capture_output=True)
            if title in PROMOTED:
                subprocess.run([arguments.cagents, "candidates", "close", candidate, "--pr",
                                f"https://github.com/{OWNER}/{project.name}/pull/{PROMOTED[title]}"],
                               check=True, capture_output=True)
            elif title in DISMISSED:
                subprocess.run([arguments.cagents, "candidates", "discard", candidate],
                               check=True, capture_output=True)
            filed.append({"id": candidate, "title": title, "project": project.name,
                          "worktree": str(worktree)})
    print(json.dumps({"projects": [str(root / name) for name in PROJECTS], "candidates": filed}))


if __name__ == "__main__":
    main()
