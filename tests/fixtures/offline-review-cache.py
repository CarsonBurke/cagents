#!/usr/bin/python3
"""Seed a native pull request review with an offline GitHub stand-in.

Run it in a session, once the app has started, before opening the review:
    scripts/native-evidence env python3 tests/fixtures/offline-review-cache.py

Pass --live to open the review without a cached snapshot. The forge serves
the review and its Git refs offline, with a different URL casing than Git.
Add --website, with --live in a fresh fixture, for the website's review: the
pull request also keys src/handler.rs and adds tests/cache.rs, and GitHub
reports docs/caching.md and src/handler.rs as already viewed.

Add --pictures, with --live, for a pull request whose description shows
pictures of the page before and after, from a branch of the project's own
history, as this repository's pull requests do.

Add --discussed, with --live, for a pull request with comments, a review that
asks for changes, checks in every state, labels and an issue it closes.

Add --device NAME, with --live, to review it in a window on the fixture
device NAME instead: the project is devices/NAME/home/project, made if
missing, and the device's gh and Git load the review there. The forge is the
fixture's one, which answers the device too.

It commits a base and a pull request head to the fixture project, checks the
head out as the worktree .worktrees/cache-key on fix/cache-key, gives the
project a github.com remote, and seeds the offline forge with #57 "Key the
response cache by locale", which that worktree heads. Then it writes the
review the app would have cached for #57 into the app's own session store:
its two changed files, src/cache.rs selected, docs/caching.md marked viewed,
and a draft line comment on src/cache.rs that was never posted.

The forge answers a pull request's own review queries as not found, so opening
#57's review loads this cache and stays read only: GitHub never confirms the
review, and the app has no authority to post from it. The objects the diff
names are this project's own, so the diff renders.

The store belongs to the running app, so the cache is written in one SQLite
transaction, as the app writes it, with an ordering the app's next save
replaces. Running it again rewrites the seed and the cache, with the draft as
it is here, and keeps the commits. Nothing here reaches the network.
"""
import json
import os
import re
from pathlib import Path
import sqlite3
import subprocess
import sys
import time

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts"))
from fixture_home import require_fixture_home

CANONICAL_SLUG = "octo-org/fixture-app"
REMOTE = f"https://github.com/{CANONICAL_SLUG}"
MIXED_CASE_REMOTE = "https://github.com/Octo-Org/Fixture-App"
REPOSITORY = {"host": "github.com", "port": None, "owner": "octo-org", "name": "fixture-app"}
# How src/github_identity.rs's gh_selector names the repository, lowercased,
# in the review_cache tables' key.
SELECTOR = "github.com/octo-org/fixture-app"
NUMBER = 57
BRANCH = "fix/cache-key"
VIEWER = "fixture"
# Not the store's clock domain, so the app's own next save supersedes it.
WRITE_EPOCH = "fixture-offline-review"
GIT_ENVIRONMENT = {
    "GIT_ALLOW_PROTOCOL": "file",
    "GIT_CONFIG_GLOBAL": "/dev/null",
    "GIT_CONFIG_NOSYSTEM": "1",
    "GIT_AUTHOR_NAME": "Fixture",
    "GIT_AUTHOR_EMAIL": "fixture@example.invalid",
    "GIT_COMMITTER_NAME": "Fixture",
    "GIT_COMMITTER_EMAIL": "fixture@example.invalid",
}

CACHE = """use std::collections::HashMap;

/// Responses kept in memory, keyed by request path.
pub struct Cache {
    entries: HashMap<String, String>,
}

impl Cache {
    pub fn new() -> Self {
        Self { entries: HashMap::new() }
    }

    pub fn get(&self, path: &str) -> Option<&String> {
        self.entries.get(&key(path))
    }

    pub fn insert(&mut self, path: &str, body: String) {
        self.entries.insert(key(path), body);
    }
}

fn key(path: &str) -> String {
    path.to_owned()
}
"""
CACHE_KEYED = """use std::collections::HashMap;

/// Responses kept in memory, keyed by locale and request path.
pub struct Cache {
    entries: HashMap<String, String>,
}

impl Cache {
    pub fn new() -> Self {
        Self { entries: HashMap::new() }
    }

    pub fn get(&self, locale: &str, path: &str) -> Option<&String> {
        self.entries.get(&key(locale, path))
    }

    pub fn insert(&mut self, locale: &str, path: &str, body: String) {
        self.entries.insert(key(locale, path), body);
    }
}

fn key(locale: &str, path: &str) -> String {
    format!("{locale}:{path}")
}
"""
HANDLER = """use crate::cache::Cache;

pub fn respond(cache: &mut Cache, path: &str) -> String {
    if let Some(body) = cache.get(path) {
        return body.clone();
    }
    let body = render(path);
    cache.insert(path, body.clone());
    body
}

fn render(path: &str) -> String {
    format!("<h1>{path}</h1>")
}
"""
HANDLER_KEYED = """use crate::cache::Cache;

pub fn respond(cache: &mut Cache, locale: &str, path: &str) -> String {
    if let Some(body) = cache.get(locale, path) {
        return body.clone();
    }
    let body = render(locale, path);
    cache.insert(locale, path, body.clone());
    body
}

fn render(locale: &str, path: &str) -> String {
    format!("<h1 lang=\\"{locale}\\">{path}</h1>")
}
"""
CACHE_TESTS = """use app::cache::Cache;

#[test]
fn a_page_cached_in_one_locale_is_not_served_in_another() {
    let mut cache = Cache::new();
    cache.insert("en", "/pricing", "Pricing".into());
    assert_eq!(cache.get("de", "/pricing"), None);
    assert_eq!(cache.get("en", "/pricing").map(String::as_str), Some("Pricing"));
}
"""
CACHING = "# Caching\n\nResponses are cached per locale and path, so a page never comes back in another language.\n"
# Read by its sections, with one of each thing such a text holds.
DESCRIPTION = """Fixes #52.

A page cached in one language was served to readers of another, because the cache kept each response under its path alone. It now keeps one for each language.

## What changes

`Cache::get` and `Cache::insert` take the locale first, and the key starts with it:

```rust
fn key(locale: &str, path: &str) -> String {
    format!("{locale}:{path}")
}
```

Responses kept under the old key are never read again and leave the cache as it fills.

## Why one cache

A cache for each language would split the memory evenly, and nine requests in ten are for English. With one, every language gets the room it uses.

## Testing

`cargo test` passes. I also asked a local server for the same page in both languages:

| Request | Before | After |
| --- | --- | --- |
| `/pricing` in English, first | Pricing | Pricing |
| `/pricing` in German, second | Pricing | **Preise** |

## Memory

An hour of recorded traffic fills 412 entries instead of 371, which is 1.9 MB more.

## Rollout

Every page is rendered once more after the deploy, so it goes out in two steps:

1. Staging, until the hit rate is back above 90%.
2. Production, outside peak hours.

## Not covered

- `Accept-Language` has to match exactly, so `de-AT` still gets English.
- The CDN keys by path too. That is #58.
"""
# {before} and {after} are where the pictures are.
PICTURED = """Invoices now show how many days they are overdue, and the overdue ones come first.

| Before | After |
| --- | --- |
| ![Before]({before}) | ![After]({after}) |

The oldest is at the top. An invoice paid late keeps no mark.
"""
PICTURES = Path(__file__).resolve().parent / "result-in-chat-scene"
# The draft's line, on the head side of src/cache.rs.
ANCHORED = '    format!("{locale}:{path}")'
DRAFT = "An empty locale makes this key \":/path\". Should it fall back to the default locale first?"


def fail(message):
    print(f"offline-review-cache: {message}", file=sys.stderr)
    raise SystemExit(2)


def git(directory, *arguments, date="2026-11-18T10:00:00Z", given=None):
    directory = require_fixture_home("fixture repository", directory)
    environment = {**os.environ, **GIT_ENVIRONMENT, "GIT_AUTHOR_DATE": date, "GIT_COMMITTER_DATE": date}
    return subprocess.run(["git", "-C", str(directory), *arguments], env=environment, check=True,
                          input=given, stdout=subprocess.PIPE, text=True).stdout.strip()


def commit(directory, files, message, date):
    for name, content in files.items():
        path = require_fixture_home("fixture repository file", directory / name)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content)
    git(directory, "add", "--", *files)
    git(directory, "commit", "--quiet", "--message", message, date=date)
    return git(directory, "rev-parse", "HEAD")


def prepare_commits(project, website=False):
    """The pull request's base and head, made once. Returns their oids."""
    worktree = project / ".worktrees" / "cache-key"
    if not git(project, "for-each-ref", f"refs/heads/{BRANCH}"):
        if worktree.exists():
            fail(f"{worktree} exists without {BRANCH}; use a fresh native-evidence fixture")
        if git(project, "status", "--porcelain"):
            fail(f"{project} has uncommitted changes; use a fresh native-evidence fixture")
        # As the app does for its own managed worktrees.
        exclude = Path(git(project, "rev-parse", "--path-format=absolute", "--git-path", "info/exclude"))
        exclude.parent.mkdir(parents=True, exist_ok=True)
        excluded = exclude.read_text(errors="replace").splitlines() if exclude.exists() else []
        if ".worktrees/" not in excluded:
            with exclude.open("a") as file:
                file.write(".worktrees/\n")
        base_files = {"src/cache.rs": CACHE}
        head_files = {"src/cache.rs": CACHE_KEYED, "docs/caching.md": CACHING}
        if website:
            base_files["src/handler.rs"] = HANDLER
            head_files |= {"src/handler.rs": HANDLER_KEYED, "tests/cache.rs": CACHE_TESTS}
        base = commit(project, base_files, "Cache responses by path", "2026-11-18T09:00:00Z")
        git(project, "update-ref", "refs/remotes/origin/main", base)
        git(project, "worktree", "add", "--quiet", "-b", BRANCH, str(worktree), base)
        head = commit(worktree, head_files, "Key the response cache by locale", "2026-11-18T09:40:00Z")
        # Pushed to origin, so the forge's seed is this worktree's pull request.
        git(project, "config", f"branch.{BRANCH}.remote", "origin")
        git(project, "config", f"branch.{BRANCH}.merge", f"refs/heads/{BRANCH}")
        git(project, "update-ref", f"refs/remotes/origin/{BRANCH}", head)
    head = git(project, "rev-parse", BRANCH)
    base = git(project, "rev-parse", "refs/remotes/origin/main")
    website_head = bool(git(project, "ls-tree", "--name-only", head, "--", "tests/cache.rs"))
    if website != website_head:
        fail(f"{BRANCH} was made {'with' if website_head else 'without'} --website; "
             "use a fresh native-evidence fixture")
    # The private mirrors a review's fetch writes; they keep both reachable.
    git(project, "update-ref", f"refs/cagents/pull/{NUMBER}/head", head)
    git(project, "update-ref", f"refs/cagents/pull/{NUMBER}/base", base)
    return {"base": base, "head": head, "merge_base": git(project, "merge-base", base, head)}


def commit_pictures(project):
    """A commit that holds only the pictures, on a branch of its own as origin has it. Returns its oid."""
    reference = f"refs/remotes/origin/{BRANCH}-screenshots"
    if not git(project, "for-each-ref", reference):
        rows = [f"100644 blob {git(project, 'hash-object', '-w', '--', str(picture))}\t{picture.name}"
                for picture in sorted(PICTURES.glob("*.png"))]
        tree = git(project, "mktree", given="\n".join(rows) + "\n")
        top = git(project, "mktree", given=f"040000 tree {tree}\tpr-screenshots\n")
        git(project, "update-ref", reference, git(project, "commit-tree", top, "-m", "Pictures of the invoices"))
    return git(project, "rev-parse", reference)


def pull_request(oids):
    """In the shape `gh pr list --json` prints and crates/cagents-repository/src/github.rs's PullRequest
    serializes, camelCase; see fixture-gh.sh."""
    return {
        "id": f"PR_fixture{NUMBER}", "number": NUMBER, "title": "Key the response cache by locale",
        "body": DESCRIPTION, "state": "OPEN", "isDraft": False, "headRefName": BRANCH, "headRefOid": oids["head"],
        "headRepository": {"name": "fixture-app"},
        "headRepositoryOwner": {"login": "octo-org", "name": None, "is_bot": False},
        "baseRefName": "main", "baseRefOid": oids["base"],
        "author": {"login": "octocat", "name": None, "is_bot": False},
        "createdAt": "2026-11-18T09:42:00Z", "updatedAt": "2026-11-18T09:42:00Z",
        "url": f"{REMOTE}/pull/{NUMBER}", "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN",
        "reviewDecision": "REVIEW_REQUIRED", "labels": [], "additions": 9, "deletions": 6,
        "changedFiles": 2, "statusCheckRollup": [],
    }


def path_bytes(path):
    """src/repository.rs's RepoPath serializes as its bytes, a JSON array."""
    return list(os.fsencode(path))


def diff_entries(project, oids):
    """Each changed path as src/repository.rs's DiffEntry, in Git's order."""
    kinds = {"A": "added", "M": "modified", "D": "deleted"}
    statuses = git(project, "diff", "--no-renames", "--name-status", oids["merge_base"], oids["head"])
    counts = git(project, "diff", "--no-renames", "--numstat", oids["merge_base"], oids["head"])
    lines = {}
    for row in counts.splitlines():
        added, removed, path = row.split("\t", 2)
        lines[path] = (int(added), int(removed))
    entries = []
    for row in statuses.splitlines():
        status, path = row.split("\t", 1)
        added, removed = lines[path]
        entries.append({"path": path_bytes(path), "old_path": None, "kind": kinds[status],
                        "added_lines": added, "removed_lines": removed})
    return entries


def seed_live_review(fixture, project, config, oids, entries, viewed=()):
    """Serve the actual Git refs without changing the configured GitHub identity."""
    upstream = fixture / "review-upstream.git"
    if require_fixture_home("fixture Git remote", upstream) != upstream:
        fail(f"{upstream} must be inside this fixture")
    if not upstream.exists():
        git(fixture, "init", "--quiet", "--bare", str(upstream))
    git(project, "push", "--quiet", upstream.as_uri(), f"+{oids['base']}:refs/heads/main",
        f"+{oids['head']}:refs/heads/{BRANCH}",
        f"+{oids['head']}:refs/pull/{NUMBER}/head")
    git(project, "config", "--replace-all", f"url.{upstream.as_uri()}.insteadOf", MIXED_CASE_REMOTE)
    write(config / "fixture-forge-canonical-repository", CANONICAL_SLUG + "\n")

    seed = pull_request(oids)
    seed["fixtureReviewFiles"] = [
        {"path": os.fsdecode(bytes(entry["path"])), "changeType": entry["kind"].upper(),
         "additions": entry["added_lines"], "deletions": entry["removed_lines"],
         "viewerViewedState": "VIEWED" if os.fsdecode(bytes(entry["path"])) in viewed else "UNVIEWED"}
        for entry in entries
    ]
    seed["additions"] = sum(entry["added_lines"] for entry in entries)
    seed["deletions"] = sum(entry["removed_lines"] for entry in entries)
    seed["changedFiles"] = len(entries)
    return seed


def snapshot(oids):
    """src/review_cache.rs's Snapshot without its files, as the store keeps it."""
    range_ = {
        "number": NUMBER, "base_branch": "main",
        "head_mirror": f"refs/cagents/pull/{NUMBER}/head", "base_mirror": f"refs/cagents/pull/{NUMBER}/base",
        "head": oids["head"], "base_tip": oids["base"], "merge_base": oids["merge_base"],
    }
    line = CACHE_KEYED.splitlines().index(ANCHORED) + 1
    draft = {
        # The authority the draft was written under; the review itself has none.
        "context": {"pull_request_id": f"PR_fixture{NUMBER}", "head_oid": oids["head"],
                    "base_oid": oids["base"], "viewer": VIEWER, "viewer_is_author": False, "pending": None},
        "range": range_,
        "destination": {"Line": {"path": "src/cache.rs", "side": "RIGHT", "start_line": line, "line": line}},
        "body": DRAFT,
    }
    return {
        "key": {"repository": REPOSITORY, "number": NUMBER},
        "viewer": VIEWER,
        "pull_request": pull_request(oids),
        "range": range_,
        "files": [],
        "unknown_paths": [],
        "selected": path_bytes("src/cache.rs"),
        "drafts": {"composer": draft, "summary": "", "event": "comment", "unknown": None},
        "drafts_changed": False,
        "drafts_owner": "fixture-offline-review",
        "drafts_version": "fixture-offline-review-1",
        "saved_ms": int(time.time() * 1000),
    }


def store_path(fixture):
    """The primary window's store, as src/instance.rs's window_database_path names it."""
    instance = os.environ.get("CAGENTS_DEVELOPMENT_INSTANCE", "")
    storage = "cagents-development" + (f"-{instance}" if instance else "")
    data = Path(os.environ.get("XDG_DATA_HOME") or fixture / "data")
    return data / storage / "sessions.sqlite3"


def write_cache(database, oids, entries):
    """One transaction, as the window store's review-cache adapter's save makes it."""
    record = json.dumps(snapshot(oids), separators=(",", ":"))
    files = [json.dumps(entry, separators=(",", ":")) for entry in entries]
    byte_size = len(record.encode()) + sum(len(entry.encode()) for entry in files)
    viewed = {"docs/caching.md"}
    connection = sqlite3.connect(database, timeout=30, isolation_level=None)
    try:
        tables = {row[0] for row in connection.execute("SELECT name FROM sqlite_master WHERE type = 'table'")}
        if not {"review_cache", "review_cache_files"} <= tables:
            fail(f"{database} has no review cache; start a session with this side's app first")
        connection.execute("BEGIN IMMEDIATE")
        for table in ("review_cache_files", "review_cache"):
            connection.execute(f"DELETE FROM {table} WHERE repository = ? AND number = ?", (SELECTOR, NUMBER))
        (latest,) = connection.execute("SELECT coalesce(max(rowid), 0) FROM review_cache").fetchone()
        connection.execute(
            "INSERT INTO review_cache(rowid, repository, number, head, viewer, record, saved_ms,"
            " write_epoch, write_order, byte_size) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            (latest + 1, SELECTOR, NUMBER, oids["head"], VIEWER, record, json.loads(record)["saved_ms"],
             WRITE_EPOCH, 0, byte_size))
        for position, (entry, text) in enumerate(zip(entries, files)):
            path = os.fsdecode(bytes(entry["path"]))
            connection.execute(
                "INSERT INTO review_cache_files(repository, number, head, path, position, entry, viewed,"
                " unverified) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                (SELECTOR, NUMBER, oids["head"], path, position, text, int(path in viewed), 0))
        connection.execute("COMMIT")
    finally:
        connection.close()


def write(path, content):
    """Whole or not at all: the forge reads it on every call."""
    partial = path.with_name(path.name + ".next")
    require_fixture_home("fixture output", partial).write_text(content)
    partial.replace(path)


def arguments(given):
    """(live, website, pictures, discussed, device) from the command line, or a usage failure."""
    usage = f"usage: scripts/native-evidence env python3 {sys.argv[0]} [--live [--website | --pictures | --discussed] [--device NAME]]"
    device = None
    if "--device" in given:
        at = given.index("--device")
        # A name fixture-ssh.sh resolves, so never `..` or a path.
        if at + 1 >= len(given) or not re.fullmatch(r"[A-Za-z0-9_-]+", given[at + 1]):
            fail(usage)
        device = given[at + 1]
        given = given[:at] + given[at + 2:]
    if given not in ([], ["--live"], *(["--live", extra] for extra in ("--website", "--pictures", "--discussed"))) or (device and not given):
        fail(usage)
    return bool(given), "--website" in given, "--pictures" in given, "--discussed" in given, device


def talk_about(pr, config):
    """Give #57 a conversation, checks in every state, labels, reviewers and
    an issue it closes."""
    def at(minute, second=0):
        return f"2026-11-18T10:{minute:02}:{second:02}Z"

    # Each workflow is a run of its own, so that the failed jobs of one can
    # run again while another is still under way.
    runs = {"CI": 570, "Documentation": 571, "macOS": 572}

    def run(name, conclusion, seconds, workflow="CI"):
        done = conclusion is not None
        number = len(pr["statusCheckRollup"]) + 1
        pr["statusCheckRollup"].append({
            "__typename": "CheckRun", "name": name, "status": "COMPLETED" if done else "IN_PROGRESS",
            "conclusion": conclusion, "workflowName": workflow, "event": "pull_request",
            "detailsUrl": f"{REMOTE}/actions/runs/{runs[workflow]}/job/{number}", "startedAt": at(12),
            "completedAt": at(12 + seconds // 60, seconds % 60) if done else None})

    run("test (ubuntu-latest)", "FAILURE", 318)
    run("test", None, 0, "macOS")
    run("lint", "SUCCESS", 48)
    run("build", "SUCCESS", 185)
    run("docs", "SKIPPED", 0, "Documentation")
    logs = config / "fixture-forge-job-logs"
    logs.mkdir(exist_ok=True)
    said_by_tests = ["##[group]Run cargo test --locked", "cargo test --locked", "##[endgroup]", "", "running 212 tests"]
    said_by_tests += [f"test handler::tests::serves_{number:03} ... ok" for number in range(140)]
    said_by_tests += ["test cache::tests::a_region_shares_its_language ... \x1b[31mFAILED\x1b[m", "",
                      "---- cache::tests::a_region_shares_its_language stdout ----",
                      "thread 'cache::tests::a_region_shares_its_language' panicked at src/cache.rs:48:9:",
                      "assertion `left == right` failed", '  left: "/index:fr-CA"', ' right: "/index:fr"', ""]
    said_by_tests += [f"test server::tests::answers_{number:03} ... ok" for number in range(71)]
    said_by_tests += ["", "test result: FAILED. 211 passed; 1 failed; 0 ignored; finished in 4.02s", "",
                      "##[error]Process completed with exit code 101."]
    steps = [("Set up job", ["Current runner version: '2.331.0'"], 1, "success"),
             ("Run tests", said_by_tests, 2, "failure"),
             ("Complete job", ["Cleaning up orphan processes"], 3, "success")]
    write(logs / "1.log", "".join(f"2026-11-18T10:17:{second:02}.1234567Z {line}\n"
                                  for _, said, second, _ in steps for line in said))
    write(logs / "1.json", json.dumps({"id": 1, "status": "completed", "conclusion": "failure", "steps": [
        {"number": number, "name": name, "status": "completed", "conclusion": conclusion,
         "started_at": f"2026-11-18T10:17:{second:02}Z", "completed_at": f"2026-11-18T10:17:{second:02}Z"}
        for number, (name, _, second, conclusion) in enumerate(steps, 1)]}) + "\n")
    pr["labels"] = [{"name": "bug", "color": "d73a4a", "description": "Something isn't working"},
                    {"name": "area: cache", "color": "0e8a16", "description": None}]
    pr["fixtureAssignees"] = ["octocat"]
    pr["fixtureRequested"] = ["hubot"]
    pr["body"] = pr["body"].replace("Fixes #52.", "Fixes #41.")
    pr["reviewDecision"] = "CHANGES_REQUESTED"

    def said(number, login, minute, body, on=pr["url"]):
        return {"id": f"IC_fixture{number}", "author": {"login": login}, "body": body, "createdAt": at(minute),
                "url": f"{on}#issuecomment-{number}"}

    def issue(number, title, login, minute, **more):
        return {"id": f"I_fixture{number}", "number": number, "url": f"{REMOTE}/issues/{number}", "title": title,
                "state": "OPEN", "createdAt": at(minute), "updatedAt": at(minute), "author": {"login": login}, **more}

    page = f"{REMOTE}/issues/41"
    write(config / "fixture-forge-issues.json", json.dumps([
        issue(41, "French visitors see the English page", "marie-l", 0, labels=pr["labels"],
              fixtureAssignees=["octocat"],
              body="Opening the home page with `Accept-Language: fr` shows English when someone English came first.\n\n"
                   "1. Clear the cache\n2. Open `/` in English\n3. Open `/` in French\n\n"
                   "The third step should be **Bonjour**.",
              fixtureComments=[
                  said(11, "octocat", 1, "The cache key leaves out the locale. #57 adds it.", page),
                  said(12, "marie-l", 3, "Thanks! It happens for `de` too.", page)],
              fixtureTimeline=[
                  {"__typename": "ClosedEvent", "actor": {"login": "hubot"}, "createdAt": at(4), "stateReason": "COMPLETED"},
                  {"__typename": "ReopenedEvent", "actor": {"login": "marie-l"}, "createdAt": at(5)}]),
        issue(44, "Say how long an entry is kept", "hubot", 6, labels=pr["labels"][1:]),
        issue(46, "Cached pages keep a header that names the visitor's own region, even after they choose another "
                  "language in the settings", "sam-w", 8),
        issue(38, "Clear the cache from the command line", "octocat", 0, state="CLOSED", stateReason="COMPLETED"),
        issue(35, "Keep the cache in Redis", "sam-w", 0, state="CLOSED", stateReason="NOT_PLANNED"),
    ], indent=1) + "\n")

    pr["fixtureComments"] = [
        said(1, "marie-l", 20, "I can still get the English page when the header is `fr-CA`. Does the key hold "
                               "the whole tag, or only the language?"),
        said(2, "octocat", 24, "Only the language, which is what `Accept-Language` is matched on:\n\n"
                               "```rust\nlet language = tag.split('-').next();\n```\n\n"
                               "I'll add a test for `fr-CA`."),
    ]
    pr["fixtureReviews"] = [{
        "id": "PRR_fixture1", "author": {"login": "fixture-reviewer"}, "state": "CHANGES_REQUESTED",
        "commit": {"oid": pr["headRefOid"]}, "submittedAt": at(31), "url": pr["url"] + "#pullrequestreview-1",
        "body": "Close. The old entries have no locale, so they would be served to everyone until they expire.",
        "comments": {"totalCount": 1}}]

    def commit(oid, headline, minute):
        return {"__typename": "PullRequestCommit", "commit": {
            "oid": oid * 40, "messageHeadline": headline, "committedDate": at(minute),
            "author": {"name": "Octo Cat", "user": {"login": "octocat"}}}}

    pr["fixtureTimeline"] = [
        commit("c", "Key the response cache by locale", 2), commit("d", "Say so in the docs", 4),
        {"__typename": "ReviewRequestedEvent", "actor": {"login": "octocat"}, "createdAt": at(6),
         "requestedReviewer": {"login": "fixture-reviewer"}},
        {"__typename": "ReviewRequestedEvent", "actor": {"login": "octocat"}, "createdAt": at(6),
         "requestedReviewer": {"login": "hubot"}},
        {"__typename": "HeadRefForcePushedEvent", "actor": {"login": "octocat"}, "createdAt": at(35)},
    ]


def discuss_changes(pr):
    """Have the discussion of src/cache.rs be of a line, and add a resolved one."""
    [thread] = pr["fixtureReviewThreads"]
    line = CACHE_KEYED.splitlines().index(ANCHORED) + 1
    thread |= {"line": line, "originalLine": line, "diffSide": "RIGHT"}
    [first] = thread["comments"]["nodes"]

    def said(number, login, minute, body):
        return first | {"id": f"PRRC_fixture{number}", "author": {"login": login}, "body": body,
                        "createdAt": f"2026-11-18T10:{minute}:00Z", "url": f"{pr['url']}#discussion_r{number}"}

    def thread_of(comments):
        return {"nodes": comments, "pageInfo": {"hasNextPage": False, "endCursor": None}}

    thread["comments"] = thread_of([
        said(57, "fixture-reviewer", 28, "An empty `locale` makes this `:/path`. Should it fall back to the default?"),
        said(58, "octocat", 33, "It should. I'll do that before this goes in.")])
    pr["fixtureReviewThreads"].append(thread | {
        "id": "PRRT_fixture58", "path": "docs/caching.md", "line": 3, "originalLine": 3, "isResolved": True,
        "comments": thread_of([said(59, "fixture-reviewer", 29, "Say that it is per path too.")])})
    pr["fixtureReviews"][0]["comments"]["totalCount"] = 2


def main():
    live, website, pictures, discussed, device = arguments(sys.argv[1:])
    fixture = os.environ.get("CAGENTS_EVIDENCE_FIXTURE")
    if not fixture:
        fail("run it in a native-evidence fixture: scripts/native-evidence env python3 " + sys.argv[0])
    fixture = require_fixture_home("CAGENTS_EVIDENCE_FIXTURE", fixture)
    project = fixture / "project"
    home = fixture / "home"
    # Never write a store or forge files except inside an evidence fixture's HOME.
    if not ((fixture / "bin").is_dir() and (project / ".git").exists() and home.is_dir()
            and Path.home().resolve() == home):
        fail(f"{fixture} is not a native-evidence fixture whose HOME is this one; start a session first")
    if device is not None:
        # The device's own home, as fixture-ssh.sh gives its daemon.
        device_home = fixture / "devices" / device / "home"
        if not device_home.is_dir():
            fail(f"{device_home} is not a fixture device's home")
        project = device_home / "project"
        if not (project / ".git").exists():
            project.mkdir(exist_ok=True)
            git(project, "init", "--quiet", "--initial-branch=main")
            git(project, "commit", "--quiet", "--allow-empty", "--message", "Fixture project",
                date="2026-11-17T13:00:00Z")
    project = require_fixture_home("fixture repository", project)
    config = require_fixture_home("XDG_CONFIG_HOME", home / ".config")
    has_origin = "origin" in git(project, "remote").split()
    if live:
        if has_origin:
            origin = git(project, "config", "--get", "remote.origin.url")
            if origin.lower() != REMOTE:
                fail(f"{project} already has a different origin; use a fresh native-evidence fixture")
    else:
        database = store_path(fixture)
        if fixture not in database.resolve().parents:
            fail(f"{database} is outside the fixture {fixture}")
        if not database.is_file():
            fail(f"{database} does not exist yet; start a session with this side's app first")
        database = require_fixture_home("workspace database", database)
    oids = prepare_commits(project, website)
    entries = diff_entries(project, oids)
    config.mkdir(exist_ok=True)
    # The switch goes on before the remote appears: a failed read while the
    # remote is there makes the app wait before asking again.
    require_fixture_home("fixture forge", config / "fixture-forge").touch()
    seeds = config / "fixture-forge-prs.json"
    others = [seed for seed in (json.loads(seeds.read_text()) if seeds.exists() else [])
              if seed.get("number") != NUMBER or not seed.get("url", "").lower().startswith(REMOTE + "/")]
    summary = {"project": str(project), "worktree": str(project / ".worktrees" / "cache-key"),
               "pull_request": f"{REMOTE}/pull/{NUMBER}", **oids}
    if live:
        pr = seed_live_review(fixture, project, config, oids, entries,
                              {"docs/caching.md", "src/handler.rs"} if website else ())
        if pictures:
            at = f"{REMOTE}/blob/{commit_pictures(project)}/pr-screenshots"
            pr["title"] = "Show overdue invoices first"
            pr["body"] = PICTURED.format(before=f"{at}/invoices-before.png?raw=true",
                                         after=f"{at}/invoices-after.png?raw=true")
        if discussed:
            talk_about(pr, config)
        if not website:
            pr["fixtureReviewThreads"] = [{
                "id": "PRRT_fixture57",
                "path": "src/cache.rs",
                "line": None,
                "originalLine": None,
                "isOutdated": False,
                "isResolved": False,
                "comments": {
                    "nodes": [{
                        "id": "PRRC_fixture57",
                        "author": {"login": "fixture-reviewer"},
                        "body": "Please keep the locale in the cache key.",
                        "createdAt": pr["updatedAt"],
                        "url": pr["url"] + "#discussion_r57",
                        "commentState": "SUBMITTED",
                    }],
                    "pageInfo": {"hasNextPage": False, "endCursor": None},
                },
            }]
        if discussed:
            discuss_changes(pr)
    else:
        pr = pull_request(oids)
        write_cache(database, oids, entries)
        summary["store"] = str(database)
    write(seeds, json.dumps([*others, pr], indent=1) + "\n")
    if not has_origin:
        git(project, "remote", "add", "origin", MIXED_CASE_REMOTE if live else REMOTE)
    elif live:
        git(project, "remote", "set-url", "origin", MIXED_CASE_REMOTE)
    print(json.dumps(summary))


if __name__ == "__main__":
    main()
