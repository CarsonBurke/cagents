#!/usr/bin/python3
"""Give a native-evidence fixture a candidates inbox to triage.

Run it in a session's fixture, with the session's `cagents` on PATH:
    scripts/native-evidence env python3 tests/fixtures/candidates-triage.py

It makes three Git projects, atlas, beacon and comet, under triage/ in the
fixture, gives each a worktree per candidate under .worktrees/ with one to
three commits of its own, and files a candidate from every worktree with
`cagents candidates create`, as the user. That is 54 candidates: a few are
then promoted or dismissed so the Closed tab has some, and a few worktrees
keep uncommitted changes, which deleting them would discard.

It prints the projects' paths and the candidates as JSON, for a steps file
to open the projects with `cagents project open`. Running it again files
nothing new: a project that exists is left as it is.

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

import json
import os
import re
import subprocess
import uuid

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

# Candidates that already went one way or the other, by title.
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


def fail(message):
    print(message, file=sys.stderr)
    sys.exit(1)


def git(directory, *arguments, date="2026-12-01T09:00:00Z"):
    environment = {**os.environ, **GIT_ENVIRONMENT,
                   "GIT_AUTHOR_DATE": date, "GIT_COMMITTER_DATE": date}
    return subprocess.run(["git", "-C", str(directory), *arguments], env=environment,
                          check=True, capture_output=True, text=True).stdout


def slug(title):
    return re.sub(r"[^a-z0-9]+", "-", title.lower()).strip("-")[:40].rstrip("-")


def lines(seed, count):
    return "".join(f"pub const STEP_{seed}_{index}: u32 = {index};\n" for index in range(count))


def prepare(project, titles):
    """The project and a worktree per title, each with commits of its own."""
    project.mkdir(parents=True)
    git(project, "init", "--quiet", "--initial-branch=main")
    (project / "src").mkdir()
    (project / "src" / "lib.rs").write_text("pub mod core;\n")
    (project / "src" / "core.rs").write_text(lines("CORE", 12))
    git(project, "add", ".")
    git(project, "commit", "--quiet", "--message", f"Start {project.name}",
        date="2026-11-20T09:00:00Z")
    worktrees = []
    for index, title in enumerate(titles):
        name = slug(title)
        worktree = project / ".worktrees" / name
        git(project, "worktree", "add", "--quiet", "-b", f"feat/{name}", str(worktree), "main")
        for commit in range(1 + index % 3):
            path = worktree / "src" / f"{name.replace('-', '_')}_{commit}.rs"
            path.write_text(lines(f"{index}_{commit}", 3 + (index * 7 + commit * 5) % 40))
            git(worktree, "add", ".")
            git(worktree, "commit", "--quiet", "--message",
                title if commit == 0 else f"{title}: follow-up {commit}",
                date=f"2026-12-0{1 + commit}T1{index % 10}:00:00Z")
        if title in DIRTY:
            (worktree / "src" / "core.rs").write_text(lines("CORE", 12) + "// unfinished\n")
        worktrees.append((title, worktree))
    return worktrees


def main():
    require_fixture_home("HOME")
    arguments = sys.argv[1:]
    cagents = "cagents"
    if len(arguments) == 2 and arguments[0] == "--cagents":
        cagents = arguments[1]
    elif arguments:
        fail(f"takes only --cagents PATH; run it as: scripts/native-evidence env python3 {sys.argv[0]}")
    fixture = os.environ.get("CAGENTS_EVIDENCE_FIXTURE")
    if not fixture:
        fail("run it in a native-evidence fixture: scripts/native-evidence env python3 " + sys.argv[0])
    fixture = Path(fixture).resolve()
    if not ((fixture / "bin").is_dir() and Path.home().resolve() == fixture / "home"):
        fail(f"{fixture} is not a native-evidence fixture whose HOME is this one; start a session first")
    root = fixture / "triage"
    root.mkdir(exist_ok=True)
    filed = []
    for name, titles in PROJECTS.items():
        project = root / name
        if project.exists():
            continue
        for title, worktree in prepare(project, titles):
            candidate = str(uuid.uuid5(uuid.NAMESPACE_URL, f"cagents-fixture:{name}:{title}"))
            subprocess.run(
                [cagents, "candidates", "create", title, "--id", candidate,
                 "--directory", str(worktree), "--base-branch", "main", "--description",
                 f"{title}.\n\nFiled from `{worktree.name}` for review."],
                check=True, capture_output=True)
            if title in PROMOTED:
                subprocess.run([cagents, "candidates", "close", candidate, "--pr",
                                f"https://github.com/octo-org/{name}/pull/{PROMOTED[title]}"],
                               check=True, capture_output=True)
            elif title in DISMISSED:
                subprocess.run([cagents, "candidates", "discard", candidate],
                               check=True, capture_output=True)
            filed.append({"id": candidate, "title": title, "project": name,
                          "worktree": str(worktree)})
    print(json.dumps({"projects": [str(root / name) for name in PROJECTS],
                      "candidates": filed}))


if __name__ == "__main__":
    main()
