#!/usr/bin/python3
"""Give a native-evidence fixture a Candidates list to triage.

Run it in a session's fixture before the projects are opened, with the
session's own `cagents`, which is not on its PATH:
    scripts/native-evidence env sh -c 'exec python3 "$0" \\
        --cagents "$CARGO_TARGET_DIR/dev-runtime/cagents"' \\
        "$PWD/tests/fixtures/candidates-triage.py"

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
- three of a teammate's pull requests, in two projects, that wait for the
  user's review;
- a worktree with nothing in it yet, for an agent that has only started;
- branches nobody has touched for weeks, `--leftovers` in each project (40);
- more filed branches, `--more` in each project (none), for a list at the
  scale of someone who files all their agents' work;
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
import shutil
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
# them, with what it says each does: some attempt the same task, as sibling
# attempts do.
PROJECTS = {
    "atlas": {
        "Cache tile lookups by zoom level":
            "Repeat lookups at one zoom level skip the index, which halves the time to pan the demo map.",
        "Stream large map exports instead of buffering":
            "Exports over 50 MB no longer hold the whole file in memory.",
        "Retry geocoder calls with jitter":
            "A failed geocoder call is tried again after a random wait of up to two seconds.",
        "Retry geocoder calls with a shared budget":
            "All requests draw their retries from one budget, so an outage can't multiply the load.",
        "Drop the unused projection shim":
            "Nothing has called the shim since the move to PROJ 9.",
        "Validate bounding boxes at the API edge":
            "A box with its corners swapped is refused instead of returning an empty map.",
        "Name the tile workers in traces":
            "Every span says which worker it ran on, so a slow one stands out.",
        "Fix the off-by-one in tile row paging":
            "The last row of every page was served twice.",
        "Precompute the antimeridian split":
            "Shapes that cross 180° are split once at import instead of on every draw.",
        "Move style parsing off the request thread":
            "A large style no longer holds up other requests while it is parsed.",
        "Document the tile cache's eviction policy":
            "Says what goes first, and how large the cache should be for a region.",
        "Bound the label collision search":
            "A crowded map stops after 4,000 comparisons and keeps the labels it has placed.",
        "Fix flicker when panning across tile seams":
            "Neighbouring tiles share one fade, so their seams no longer flash.",
        "Report geocoder latency per region":
            "The dashboard splits the slowest 5% of calls by region.",
        "Replace the hand-rolled LRU with the shared one":
            "Removes 140 lines, and tile evictions now show in the cache metrics.",
        "Pin the projection library to a patched release":
            "The pinned release no longer crashes on a damaged grid file.",
        "Skip empty layers when composing tiles":
            "Tiles without labels compose about a third faster.",
        "Fix the stale-while-revalidate header on tiles":
            "Browsers were told to keep a stale tile for a day instead of a minute.",
        "Add a test for polar tile coordinates":
            "Covers the two rows nearest each pole, which nothing tested.",
        "Parallelize the overview pyramid build":
            "The nightly build uses every core and takes 6 minutes instead of 22.",
    },
    "beacon": {
        "Batch outgoing webhooks per tenant":
            "Events for one tenant leave in a single request every 250 ms.",
        "Back off webhook retries exponentially":
            "Each retry waits twice as long as the one before it.",
        "Back off webhook retries with a cap":
            "Retries slow down to one every 15 minutes and stop after a day.",
        "Sign webhook payloads with rotating keys":
            "An endpoint can accept the old key for a day after a rotation.",
        "Expire idempotency keys after a day":
            "The key table stops growing, and a repeat within a day is still recognised.",
        "Show delivery attempts on the event page":
            "Each attempt lists its time, status and response.",
        "Fix the duplicate send after a timeout":
            "A delivery that arrived but answered too late is no longer sent again.",
        "Move the dead-letter sweep to a schedule":
            "The sweep runs every hour instead of after each failure.",
        "Rate-limit test deliveries from the dashboard":
            "Allows ten test deliveries a minute for each endpoint.",
        "Record the response body on failed deliveries":
            "Keeps the first 2 KB of what the endpoint answered.",
        "Truncate oversized payload previews":
            "Previews stop at 64 KB, so opening a large event no longer freezes the page.",
        "Fix the timezone in delivery timestamps":
            "Times were shown in the server's timezone instead of the reader's.",
        "Add a replay button for failed events":
            "A failed event can be sent again from its page, with its original payload.",
        "Split the delivery worker by priority":
            "Test deliveries wait behind real ones.",
        "Drop the legacy XML payload format":
            "No endpoint has asked for XML in the last 90 days.",
        "Validate endpoint URLs before saving":
            "Private addresses and URLs without https are refused.",
        "Explain signature failures in the log":
            "The log says which part of the signature didn't match.",
        "Count deliveries per endpoint per hour":
            "Adds the counts the usage page needs.",
    },
    "comet": {
        "Speed up the search index rebuild":
            "Rebuilding the sample index takes 4 minutes instead of 19.",
        "Highlight matched terms in results":
            "Highlights other forms of a word too, not only the one typed.",
        "Fix ranking ties for identical scores":
            "Equal scores fall back to the newest document, so pages stop reordering.",
        "Stem queries in German and Dutch":
            "Compound words match their parts in both languages.",
        "Paginate results with a stable cursor":
            "Results no longer repeat or go missing when documents arrive between pages.",
        "Cache facet counts per query":
            "Filtering the same results again reuses their counts.",
        "Debounce search-as-you-type requests":
            "Sends one request when typing pauses instead of one for every key.",
        "Fix the empty state when filters exclude everything":
            "Says which filter removed the results, and offers to clear it.",
        "Log slow queries with their plan":
            "Any query over 500 ms is logged with the plan it ran.",
        "Boost recent documents in ranking":
            "Documents from the last week rank above older ones with the same score.",
        "Boost recent documents with a decay curve":
            "A document's age counts for a little more every week.",
        "Remove the deprecated fuzzy flag":
            "The flag has done nothing since version 3.",
        "Index document titles separately":
            "A match in the title counts for three in the text.",
        "Fix crash on queries with only stop words":
            "Such a query now searches for its words as typed.",
        "Show the query's spelling suggestion":
            "Suggests a spelling when a query finds fewer than three results.",
        "Warm the index after deploys":
            "The first search after a deploy takes 80 ms instead of 3 seconds.",
    },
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

# Branches nobody filed, by project: the branch, its commits' messages oldest
# first, how long ago it was last touched, and how many files it leaves
# uncommitted. Two attempts at one task share its words.
UNFILED = {
    "atlas": [
        ("fix/seam-rounding",
         ["Round tile seams to whole pixels\n\n"
          "Half-pixel offsets left a hairline between tiles at some zoom levels."],
         35 * MINUTE, 0),
        ("perf/label-cache-a",
         ["Cache label layouts between frames\n\nKeyed by a label's text and its size."], 9 * HOUR, 0),
        ("perf/label-cache-b",
         ["Cache label layouts between frames\n\nKeyed by a label's text alone, then scaled to the zoom level.",
          "Drop layouts off screen"],
         10 * HOUR, 0),
    ],
    "beacon": [
        ("feat/endpoint-health",
         ["Show each endpoint's recent failures\n\n"
          "A strip of its last fifty deliveries, red where one failed.",
          "Count timeouts as failures"],
         4 * HOUR, 0),
        ("fix/utf8-headers", ["Keep non-ASCII header values intact"], 2 * DAY, 0),
    ],
    "comet": [
        ("spike/synonyms", [], 3 * HOUR, 2),
        ("idea/ranking-notes", [], 1 * HOUR, 0),
        ("feat/saved-searches",
         ["Let people save a search\n\nSaved searches sit above the box and run again with one press."],
         30 * HOUR, 0),
    ],
}

# Pull requests, by project: the number, the title, the branch, or None for
# the promoted candidate's own, how long ago it was updated, and what sets it
# apart from an open one whose checks passed. `here` is False for a branch
# only GitHub has. `lines` are those it adds and removes, and `files` how many
# it changes; a promoted candidate's are its branch's own. `body` is its
# description, by default what the promoted candidate says, and `opened` how
# long before its update it was opened. `author` is another's login, and
# `asked` how many times they asked the user to review it.
PULL_REQUESTS = {
    "atlas": [
        (52, "Drop the unused projection shim", None, 5 * HOUR, {"review": "APPROVED"}),
        (48, "Serve vector tiles beside raster ones", "feat/vector-tiles", 2 * HOUR,
         {"checks": "running", "lines": (612, 88), "files": 14, "opened": 2 * DAY,
          "body": "## What changes\n\n"
                  "Maps can ask for vector tiles at `/v2/tiles`; raster tiles stay the default.\n\n"
                  "## How\n\n"
                  "Both kinds are drawn from the same source tiles, so nothing is imported twice.\n\n"
                  "## Testing\n\n"
                  "- Compared 400 tiles of the demo region with their raster versions.\n"
                  "- `cargo test -p atlas-tiles`\n"}),
        (50, "Load projections the first time a map needs them", "perf/lazy-projections", 26 * HOUR,
         {"here": False, "review": "APPROVED", "lines": (143, 61), "files": 5,
          "body": "The server starts in 0.4 s instead of 3.1 s, because it no longer loads all 270 "
                  "projections first."}),
        (44, "Rewrite the style parser as a state machine", "refactor/style-parser", 3 * DAY,
         {"draft": True, "checks": None, "lines": (1840, 932), "files": 23, "opened": 6 * DAY,
          "body": "Parses the styles we have in a quarter of the time. Its errors still need their line "
                  "numbers back."}),
        (39, "Cache geocoder misses for a minute", "fix/geocoder-misses", 4 * DAY,
         {"state": "MERGED", "body": "An address nobody can find is looked up once a minute at most."}),
        (51, "Draw contour lines from the elevation grid", "contour-lines", 9 * HOUR,
         {"here": False, "author": "teammate", "asked": 1, "review": "REVIEW_REQUIRED",
          "lines": (268, 40), "files": 6, "body": "Contours are drawn every 20 m, and labelled every 100 m."}),
        (47, "Sign tile addresses that expire", "signed-tiles", 30 * HOUR,
         {"here": False, "author": "teammate", "asked": 1, "review": "REVIEW_REQUIRED",
          "lines": (91, 7), "files": 3, "body": "An address stops working an hour after it was given out."}),
    ],
    "beacon": [
        (61, "Expire idempotency keys after a day", None, 2 * DAY, {"state": "MERGED"}),
        (58, "Group deliveries by endpoint on the dashboard", "feat/delivery-groups", 6 * HOUR,
         {"review": "CHANGES_REQUESTED", "lines": (204, 57), "files": 8, "opened": 3 * DAY,
          "mergeable": "CONFLICTING",
          "body": "One row for each endpoint, those with failures first.\n\n"
                  "The totals still count every delivery, as before."}),
        (60, "Page through delivery history with a cursor", "feat/history-cursor", 2 * DAY,
         {"here": False, "lines": (97, 12), "files": 4,
          "body": "The last page of a busy endpoint's history loads as fast as the first."}),
        (55, "Try a second queue for large payloads", "spike/large-queue", 3 * DAY,
         {"state": "CLOSED", "body": "Large payloads wait in a queue of their own. Small ones got no faster."}),
    ],
    "comet": [
        (73, "Remove the deprecated fuzzy flag", None, 7 * HOUR, {"checks": "failed"}),
        (70, "Explain why a result ranked where it did", "feat/rank-explainer", 28 * HOUR,
         {"review": "REVIEW_REQUIRED", "lines": (310, 24), "files": 7, "opened": 20 * HOUR,
          "body": "Hovering a result shows what its score is made of."}),
        (66, "Support quoted phrases in queries", "feat/quoted-phrases", 24 * DAY,
         {"lines": (420, 35), "files": 9, "opened": 4 * DAY, "mergeable": "CONFLICTING",
          "body": "Words in quotes must appear together and in order."}),
        (72, "Rank recent pages above old ones", "rank-recent", 11 * HOUR,
         {"here": False, "author": "teammate", "asked": 1, "review": "REVIEW_REQUIRED",
          "lines": (74, 18), "files": 4, "body": "A page's score halves with every year it wasn't edited."}),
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


# More filed work, for `--more`: a verb and a subject to a branch.
MORE_VERBS = {
    "Cache": "Keeps {} in memory between requests, so the second one doesn't wait.",
    "Trace": "Says in every trace how long {} took.",
    "Harden": "A damaged input no longer takes {} down.",
}


def more_filed(name):
    """More titles to file in this project, with what each does."""
    return {f"{verb} {subject}": does.format(subject)
            for verb, does in MORE_VERBS.items() for subject in OLD_SUBJECTS[name]}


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


# What every project's main branch has for a pull request to remove lines from.
TABLE = lines("TABLE", 1000)


def commit(directory, files, message, at):
    """Commits these files, each a name and what it then holds."""
    for name, content in files.items():
        path = directory / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content)
    git(directory, "add", "--", *files)
    git(directory, "commit", "--quiet", "--message", message, at=at)


def change(directory, names, at):
    """Leaves these files changed and uncommitted, as of `at`."""
    for name in names:
        path = directory / name
        path.write_text((path.read_text() if path.exists() else "") + "// unfinished\n")
        os.utime(path, (at, at))


def worktree_on(project, name, folder):
    worktree = project / ".worktrees" / folder
    git(project, "worktree", "add", "--quiet", "-b", name, str(worktree), "main")
    return worktree


def branch(project, name, commits, at, size=12, uncommitted=(), folder=None):
    """A worktree on a branch of its own, its last commit made `at` and the
    ones before it an hour apart. Returns where it is."""
    folder = folder or slug(name)
    worktree = worktree_on(project, name, folder)
    for index, message in enumerate(commits):
        commit(worktree, {f"src/{folder.replace('-', '_')}_{index}.rs": lines(index, size + 5 * index)},
               message, at - HOUR * (len(commits) - 1 - index))
    change(worktree, uncommitted, at)
    return worktree


def pull_request_branch(project, name, title, at, added, removed, files):
    """A worktree on a pull request's branch: one commit that adds and removes
    this many lines in this many files. The removed ones are the main branch's
    own, from `src/table.rs`."""
    folder = slug(name)
    new = files - 1
    changed = {"src/table.rs": "".join(TABLE.splitlines(keepends=True)[removed:])}
    for index in range(new):
        changed[f"src/{folder.replace('-', '_')}_{index}.rs"] = lines(
            index, added // new + (index < added % new))
    commit(worktree_on(project, name, folder), changed, title, at)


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
    (project / "src" / "table.rs").write_text(TABLE)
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
            pull_request_branch(project, head, title, NOW - age, *size_of(how))
    old = [f"{verb} {subject}" for verb in OLD_VERBS for subject in OLD_SUBJECTS[name]]
    for index, title in enumerate(old[:leftovers]):
        branch(project, f"old/{slug(title)}", [title], NOW - (14 + index * 105 // leftovers) * DAY)
    if name == "atlas":
        # No candidates: the main checkout's own unsaved changes, and a commit
        # no branch holds.
        change(project, ["src/core.rs"], NOW - HOUR)
        detached = project / ".worktrees" / "bisect-labels"
        git(project, "worktree", "add", "--quiet", "--detach", str(detached), "main")
        commit(detached, {"src/bisect.rs": lines("BISECT", 4)}, "Try halving the label pass", NOW - 5 * HOUR)
    return filed


def size_of(how):
    """The lines a pull request adds and removes, and its files."""
    return *how.get("lines", (36, 9)), how.get("files", 3)


def measured(project, head):
    """The same of a branch the project has, as GitHub counts it."""
    changes = [line.split("\t")[:2] for line in
               git(project, "diff", "--numstat", f"main...{head}").splitlines()]
    return sum(int(added) for added, _ in changes), sum(int(removed) for _, removed in changes), len(changes)


def changed_files(project, head):
    """The files it changes, as a review of it reads them."""
    kinds = {"A": "ADDED", "M": "MODIFIED", "D": "DELETED"}
    def rows(form):
        return git(project, "diff", "--no-renames", form, f"main...{head}").splitlines()
    kind = {path: kinds[status] for status, path in (row.split("\t", 1) for row in rows("--name-status"))}
    return [{"path": path, "changeType": kind[path], "additions": int(added), "deletions": int(removed),
             "viewerViewedState": "UNVIEWED"}
            for added, removed, path in (row.split("\t", 2) for row in rows("--numstat"))]


def serve(project, served):
    """Has the project fetch its pull requests from a repository beside it, so
    that they can be reviewed. The remote's address stays GitHub's."""
    served = require_fixture_home("fixture Git remote", served)
    served.parent.mkdir(exist_ok=True)
    git(project, "init", "--quiet", "--bare", "--initial-branch=main", str(served))
    refs = ["main:refs/heads/main"]
    for number, title, head, _, how in PULL_REQUESTS[project.name]:
        if how.get("here", True):
            head = head or f"feat/{slug(title)}"
            refs += [f"{head}:refs/heads/{head}", f"{head}:refs/pull/{number}/head"]
    git(project, "push", "--quiet", served.as_uri(), *refs)
    git(project, "config", f"url.{served.as_uri()}.insteadOf", f"https://github.com/{OWNER}/{project.name}")


def when(age):
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(NOW - age))


def seed(project, number, title, head, age, how):
    """A pull request in the shape `gh pr list --json` prints; see
    fixture-gh.sh."""
    remote = f"https://github.com/{OWNER}/{project.name}"
    head = head or f"feat/{slug(title)}"
    updated = when(age)
    here = how.get("here", True)
    # From the branch itself, so that a pull request's size is that of the
    # changes it opens with.
    additions, deletions, files = measured(project, head) if here else size_of(how)
    mergeable = how.get("mergeable", "MERGEABLE")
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
    # One whose branch only GitHub has can be listed, but not reviewed.
    review = {"baseRefOid": git(project, "rev-parse", "main"),
              "fixtureReviewFiles": changed_files(project, head)} if here else {}
    return {
        **review, "id": f"PR_{project.name}{number}", "number": number, "title": title,
        "body": how.get("body") or PROJECTS[project.name][title],
        "state": how.get("state", "OPEN"), "isDraft": how.get("draft", False), "headRefName": head,
        "headRefOid": git(project, "rev-parse", head) if here else
                      hashlib.sha1(head.encode()).hexdigest(),
        "baseRefName": "main", "headRepositoryOwner": {"login": OWNER},
        "headRepository": {"name": project.name}, "author": {"login": how.get("author", "fixture")},
        "fixtureReviewRequests": how.get("asked", 0),
        "createdAt": when(age + how.get("opened", 3 * HOUR)), "updatedAt": updated,
        "url": f"{remote}/pull/{number}", "labels": [], "mergeable": mergeable,
        "mergeStateStatus": "CLEAN" if mergeable == "MERGEABLE" else "DIRTY",
        "reviewDecision": how.get("review"), "statusCheckRollup": checks,
        "additions": additions, "deletions": deletions, "changedFiles": files,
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
    parser.add_argument("--more", type=int, default=0, metavar="N", choices=range(19),
                        help="more branches filed as candidates, in each project")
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
    # A project made without its candidates filed would be left that way.
    if not shutil.which(arguments.cagents):
        fail(f"{arguments.cagents} is not an executable; name the session's with --cagents")
    root = fixture / "triage"
    root.mkdir(exist_ok=True)
    titles = {name: {**known, **dict(list(more_filed(name).items())[:arguments.more])}
              for name, known in PROJECTS.items()}
    made = [(root / name, prepare(root / name, titles[name], arguments.leftovers))
            for name in PROJECTS if not (root / name).exists()]
    # The switch goes on before the projects are opened, or a candidate is
    # filed from one: a failed read while a remote is there makes the app wait
    # before asking again.
    config = require_fixture_home("XDG_CONFIG_HOME", home / ".config")
    config.mkdir(exist_ok=True)
    require_fixture_home("fixture forge", config / "fixture-forge").touch()
    for project, _ in made:
        serve(project, fixture / "triage-served" / f"{project.name}.git")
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
                 f"{titles[project.name][title]}\n\nFiled from `{worktree.name}` for review."],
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
