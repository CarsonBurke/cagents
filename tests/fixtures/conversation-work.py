#!/usr/bin/python3
"""Give a native-evidence fixture a Claude conversation with work to show.

Run it in a session's fixture, then start a Claude chat in the project:
    scripts/native-evidence env python3 tests/fixtures/conversation-work.py

It adds five worktrees of the fixture project under .worktrees/, gives the
project a github.com remote, seeds the offline forge with the pull requests
they head and two others, and writes home/.claude/fixture-frames.jsonl from
conversation-work/frames.jsonl. The next Claude turn in the fixture then
replays a conversation that

- opened #41 (`gh pr create`) from fix/cache-key, whose checks are passing,
  running and failing, and left a test there uncommitted;
- pushed feat/retry-budget, the branch of the open #38, all checks passing;
- pushed feat/cache-metrics, whose #44 then merged after main was merged
  into it on GitHub, so its head there is not the worktree's commit;
- merged #35 (`gh pr merge`), which the project never fetched;
- edited docs/locale-notes, a worktree with no pull request;
- reworked octocat's open #47 on pr-47-rework, a local branch made from its
  head, whose commit there is not pushed to it;
- mentioned #12 by URL and #29 by number.

The conversation's inspector lists these as its Work. Every Claude turn in
the fixture replays the same frames until fixture-frames.jsonl is removed.

The open pull requests and the two it merged can be reviewed in a pane: the
forge lists their files, and Git fetches their commits from fixture-app.git, a
repository beside the project that stands in for the one on github.com. #35 and
#44 are on main there, which the project has not fetched. #41 was pushed to
after both, so main is where GitHub recorded it for #41, and past where it did
for the others.

With --device NAME it prepares the fixture device NAME instead: the project
is devices/NAME/home/project, made if missing, and the frames go in that
device's home, so a Claude chat in a window on the device has this work
there. The forge is the fixture's one, which answers the device too; its
pull requests then head the device project's commits, not this computer's.
Running it again rewrites the forge seeds and frames and keeps the worktrees.

With --merged N the conversation also opened and merged N more pull requests,
#100 onwards, so its Work list is long and mostly merged, as a long-running
conversation's becomes.

With --prompt TEXT only a turn whose prompt has TEXT in it replays all this,
so that a chat can start an agent that does this work and do none itself.

With --survey the turn answers with a table of other people's pull requests
instead, #211 to #300: eight are among the fifty newest, which the window's own
listing holds, and twelve are older, which only the conversation's list names.

With --author-pushed, octocat has since pushed to #47 from elsewhere: its
head is a commit this repository has not fetched, nor can, so #47 can't be
reviewed then. Run it again with the flag while the app shows the conversation
to see #47 move under the rework.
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
import shlex
import subprocess
import tempfile

HERE = Path(__file__).resolve().parent
REMOTE = "https://github.com/octo-org/fixture-app"
# Fixed authorship and dates: only the fixture project's own first commit,
# which native-evidence makes, differs between sessions.
GIT_ENVIRONMENT = {
    "GIT_CONFIG_GLOBAL": "/dev/null",
    "GIT_CONFIG_NOSYSTEM": "1",
    "GIT_AUTHOR_NAME": "Fixture",
    "GIT_AUTHOR_EMAIL": "fixture@example.invalid",
    "GIT_COMMITTER_NAME": "Fixture",
    "GIT_COMMITTER_EMAIL": "fixture@example.invalid",
}

CACHE = "pub fn key(path: &str) -> String {\n    path.to_owned()\n}\n"
CACHE_KEYED = 'pub fn key(path: &str, locale: &str) -> String {\n    format!("{locale}:{path}")\n}\n'
CACHE_TESTED = CACHE_KEYED + (
    "\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn keys_differ_by_locale() {\n"
    '        assert_ne!(super::key("/", "en"), super::key("/", "fr"));\n    }\n}\n')
RETRY = "pub const ATTEMPTS: u32 = 5;\n"
RETRY_ATTEMPTS = RETRY + "\npub fn attempts() -> u32 {\n    ATTEMPTS\n}\n"
RETRY_BUDGET = RETRY_ATTEMPTS.replace(
    RETRY, "pub const ATTEMPTS: u32 = 3;\n"
    "pub const BUDGET: std::time::Duration = std::time::Duration::from_secs(20);\n")
METRICS = "pub fn record_miss(path: &str) {\n    let _ = path;\n}\n"
METRICS_LOCALE = "pub fn record_miss(path: &str, locale: &str) {\n    let _ = (path, locale);\n}\n"
PAGES = "pub fn page(items: &[u32], number: usize) -> &[u32] {\n    let start = number * 20;\n    &items[start.min(items.len())..(start + 20).min(items.len())]\n}\n"
PAGES_CURSOR = PAGES + (
    "\npub fn after(items: &[u32], cursor: u32) -> &[u32] {\n"
    "    let start = items.partition_point(|item| *item <= cursor);\n"
    "    &items[start..(start + 20).min(items.len())]\n}\n")
FLAGS = "/// The response cache.\npub const CACHE: bool = true;\n"
FLAGS_LEGACY = FLAGS + "/// The cache it replaced, kept for one release.\npub const LEGACY_CACHE: bool = false;\n"
FLAG_NOTES = "# Flags\n\n`CACHE` turns the response cache on.\n"
FLAG_NOTES_LEGACY = FLAG_NOTES.replace(
    "turns the response cache on.", "turns the response cache on, `LEGACY_CACHE` the one it replaced.")
LEGACY_CACHE = (
    "use std::collections::HashMap;\n\n"
    "pub fn get(entries: &HashMap<String, String>, path: &str) -> Option<String> {\n"
    "    entries.get(path).cloned()\n}\n\n"
    "pub fn put(entries: &mut HashMap<String, String>, path: &str, body: &str) {\n"
    "    entries.insert(path.to_owned(), body.to_owned());\n}\n")
LOCALES = "# Locales\n\nResponses are cached per path.\n"
LOCALES_NOTED = LOCALES.replace(
    "Responses are cached per path.",
    "Responses are cached per path and locale, so a page never comes back in another language.")


def fail(message):
    print(f"conversation-work: {message}", file=sys.stderr)
    raise SystemExit(2)


def git(directory, *arguments, date="2026-11-17T15:00:00Z"):
    environment = {**os.environ, **GIT_ENVIRONMENT, "GIT_AUTHOR_DATE": date, "GIT_COMMITTER_DATE": date}
    return subprocess.run(["git", "-C", str(directory), *arguments], env=environment, check=True,
                          stdout=subprocess.PIPE, text=True).stdout.strip()


def commit(directory, files, message, date):
    """Commits `files` as their new contents, or None for one deleted."""
    for name, content in files.items():
        path = directory / name
        if content is None:
            path.unlink()
            continue
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content)
    git(directory, "add", "--", *files)
    git(directory, "commit", "--quiet", "--message", message, date=date)
    return git(directory, "rev-parse", "HEAD")


def track(project, branch, oid):
    """Records `branch` as pushed to origin at `oid`, as a push leaves it."""
    git(project, "config", f"branch.{branch}.remote", "origin")
    git(project, "config", f"branch.{branch}.merge", f"refs/heads/{branch}")
    git(project, "update-ref", f"refs/remotes/origin/{branch}", oid)


def prepare_worktrees(project):
    """The project's five worktrees, made once. Returns their branches' oids."""
    worktrees = project / ".worktrees"
    # The last step tracks the retry budget's branch; until then, nothing is.
    started = (worktrees / "cache-key").exists()
    finished = bool(git(project, "for-each-ref", "refs/remotes/origin/feat/retry-budget"))
    if started and not finished:
        fail(f"{worktrees} was left half made by an earlier run; use a fresh native-evidence fixture")
    if not started:
        if git(project, "status", "--porcelain"):
            fail(f"{project} has uncommitted changes; use a fresh native-evidence fixture")
        # As the app does for its own managed worktrees.
        exclude = Path(git(project, "rev-parse", "--path-format=absolute", "--git-path", "info/exclude"))
        exclude.parent.mkdir(parents=True, exist_ok=True)
        excluded = exclude.read_text(errors="replace").splitlines() if exclude.exists() else []
        if ".worktrees/" not in excluded:
            with exclude.open("a") as file:
                file.write(".worktrees/\n")
        base = commit(project, {"src/cache.rs": CACHE, "src/retry.rs": RETRY, "src/metrics.rs": METRICS,
                                "src/flags.rs": FLAGS_LEGACY, "src/legacy_cache.rs": LEGACY_CACHE,
                                "docs/flags.md": FLAG_NOTES_LEGACY, "docs/locales.md": LOCALES},
                      "Add the cache, retry and locale modules", "2026-11-17T14:00:00Z")
        git(project, "update-ref", "refs/remotes/origin/main", base)
        for name, branch in (("cache-key", "fix/cache-key"), ("retry-budget", "feat/retry-budget"),
                             ("locale-notes", "docs/locale-notes"), ("cache-metrics", "feat/cache-metrics")):
            git(project, "worktree", "add", "--quiet", "-b", branch, str(worktrees / name), base)
        cache = commit(worktrees / "cache-key", {"src/cache.rs": CACHE_KEYED},
                       "Key the response cache by locale", "2026-11-17T15:18:00Z")
        track(project, "fix/cache-key", cache)
        (worktrees / "cache-key" / "src/cache.rs").write_text(CACHE_TESTED)
        commit(worktrees / "retry-budget", {"src/retry.rs": RETRY_ATTEMPTS},
               "Retry failed requests", "2026-11-17T14:30:00Z")
        retry = commit(worktrees / "retry-budget", {"src/retry.rs": RETRY_BUDGET},
                       "Bound the retry budget", "2026-11-17T15:08:00Z")
        (worktrees / "locale-notes" / "docs/locales.md").write_text(LOCALES_NOTED)
        metrics = commit(worktrees / "cache-metrics", {"src/metrics.rs": METRICS_LOCALE},
                         "Count cache misses per locale", "2026-11-17T15:12:00Z")
        track(project, "feat/cache-metrics", metrics)
        # Someone else's #47, fetched, and a local rework of it on a branch
        # of its own that nothing was pushed from.
        git(project, "worktree", "add", "--quiet", "-b", "pr-47-rework", str(worktrees / "page-rework"), base)
        pages = commit(worktrees / "page-rework", {"src/pages.rs": PAGES},
                       "Page the archive by number", "2026-11-16T10:00:00Z")
        git(project, "update-ref", "refs/remotes/origin/octo/numbered-pages", pages)
        commit(worktrees / "page-rework", {"src/pages.rs": PAGES_CURSOR},
               "Page the archive from a cursor", "2026-11-17T15:30:00Z")
        track(project, "feat/retry-budget", retry)
    return {
        "base": git(project, "rev-parse", "main"),
        "cache": git(project, "rev-parse", "fix/cache-key"),
        "retry_base": git(project, "rev-parse", "feat/retry-budget~1"),
        "retry": git(project, "rev-parse", "feat/retry-budget"),
        "metrics": git(project, "rev-parse", "feat/cache-metrics"),
        "pages": git(project, "rev-parse", "refs/remotes/origin/octo/numbered-pages"),
    }


def merge_on_github(clone, oids):
    """#35 merges, then #44 takes main in and merges too, by squash as GitHub
    does it. Returns `oids` with the commits this makes in `clone`."""
    def squash(head, base, message, date):
        return git(clone, "commit-tree", f"{head}^{{tree}}", "-p", base, "-m", message, date=date)

    git(clone, "checkout", "--quiet", "--detach", oids["base"])
    legacy = commit(clone, {"src/flags.rs": FLAGS, "src/legacy_cache.rs": None, "docs/flags.md": FLAG_NOTES},
                    "Drop the legacy cache flag", "2026-11-17T14:50:00Z")
    without_legacy = squash(legacy, oids["base"], "Drop the legacy cache flag (#35)", "2026-11-17T14:55:00Z")
    git(clone, "checkout", "--quiet", "--detach", oids["metrics"])
    git(clone, "merge", "--quiet", "--no-ff", "-m", "Merge branch 'main' into feat/cache-metrics", without_legacy,
        date="2026-11-17T15:14:00Z")
    metrics = git(clone, "rev-parse", "HEAD")
    main = squash(metrics, without_legacy, "Count cache misses per locale (#44)", "2026-11-17T15:16:00Z")
    return {**oids, "legacy": legacy, "main_after_35": without_legacy, "metrics_merged": metrics,
            "main_after_44": main}


def serve(project, oids):
    """Gives the project's Git a repository to fetch from and push to. Returns
    it, and `oids` with the commits only GitHub has.

    The project's remote is still github.com, by which the app knows the
    repository; only Git's own transfers go to the one on this disk."""
    served = require_fixture_home("fixture Git remote", project.parent / "fixture-app.git")
    if not served.exists():
        git(project, "init", "--quiet", "--bare", "--initial-branch=main", str(served))
    # Made in a clone of its own, so the project has none of it until it fetches.
    with tempfile.TemporaryDirectory(prefix="fixture-app-", dir=project.parent) as directory:
        clone = Path(directory) / "clone"
        git(project, "clone", "--quiet", "--shared", str(project), str(clone))
        oids = merge_on_github(clone, oids)
        # The branches it still has, and what it keeps for every pull request.
        refs = {"refs/heads/main": oids["main_after_44"], "refs/pull/44/head": oids["metrics_merged"],
                "refs/pull/35/head": oids["legacy"]}
        for number, branch, oid in ((41, "fix/cache-key", oids["cache"]), (38, "feat/retry-budget", oids["retry"]),
                                    (47, "octo/numbered-pages", oids["pages"])):
            refs[f"refs/heads/{branch}"] = refs[f"refs/pull/{number}/head"] = oid
        git(clone, "push", "--quiet", "--force", served.as_uri(), *(f"{oid}:{ref}" for ref, oid in refs.items()))
    git(project, "config", "--replace-all", f"url.{served.as_uri()}.insteadOf", REMOTE)
    return served, oids


def reviewed(repository, base, head):
    """A pull request's commits and changed files, as its review reads them.
    `base` is where its base branch was when it was last pushed to, or merged."""
    kinds = {"A": "ADDED", "M": "MODIFIED", "D": "DELETED"}
    def diff(form):
        return git(repository, "diff", "--no-renames", form, f"{base}...{head}").splitlines()
    changed = {path: kinds[status] for status, path in (row.split("\t", 1) for row in diff("--name-status"))}
    files = []
    for row in diff("--numstat"):
        added, removed, path = row.split("\t", 2)
        files.append({"path": path, "changeType": changed[path], "additions": int(added),
                      "deletions": int(removed), "viewerViewedState": "UNVIEWED"})
    return {"baseRefOid": base, "headRefOid": head, "fixtureReviewFiles": files, "changedFiles": len(files),
            "additions": sum(file["additions"] for file in files),
            "deletions": sum(file["deletions"] for file in files)}


JOBS = {"build": 1, "lint": 2, "test": 3}


def check_run(name, status, conclusion, started, completed=None):
    return {"__typename": "CheckRun", "name": name, "workflowName": "CI", "status": status,
            "conclusion": conclusion, "startedAt": started, "completedAt": completed,
            "detailsUrl": f"{REMOTE}/actions/runs/7001/job/{JOBS[name]}"}


def pull_requests(served, oids, author_pushed=False):
    """Seeds in the shape `gh pr list --json` prints; see fixture-gh.sh."""
    def pull(number, title, state, branch, author, updated, **extra):
        return {
            "id": f"PR_fixture{number}", "number": number, "title": title, "body": "", "state": state,
            "isDraft": False, "headRefName": branch, "headRefOid": extra.pop("head", "0" * 40),
            "baseRefName": "main", "baseRefOid": oids["base"],
            "headRepositoryOwner": {"login": "octo-org"}, "headRepository": {"name": "fixture-app"},
            "author": {"login": author}, "createdAt": updated, "updatedAt": updated,
            "url": f"{REMOTE}/pull/{number}", "labels": [], "mergeable": "MERGEABLE",
            "mergeStateStatus": "CLEAN", "reviewDecision": None, "statusCheckRollup": [], **extra}
    return [
        pull(41, "Key the response cache by locale", "OPEN", "fix/cache-key", "fixture",
             "2026-11-17T15:20:00Z", **reviewed(served, oids["main_after_44"], oids["cache"]), body=(
                 "Don't share response cache entries across locales.\n\n"
                 "A page rendered in one language was served to the next visitor in any other. "
                 "The key is now the locale and the path, so every entry already cached is missed once."),
             reviewDecision="REVIEW_REQUIRED", mergeStateStatus="UNSTABLE", statusCheckRollup=[
                 check_run("build", "COMPLETED", "SUCCESS", "2026-11-17T15:20:10Z", "2026-11-17T15:22:40Z"),
                 check_run("lint", "COMPLETED", "FAILURE", "2026-11-17T15:20:10Z", "2026-11-17T15:21:05Z"),
                 check_run("test", "IN_PROGRESS", "", "2026-11-17T15:20:10Z")]),
        pull(38, "Bound the retry budget", "OPEN", "feat/retry-budget", "fixture",
             "2026-11-17T15:10:00Z", **reviewed(served, oids["main_after_35"], oids["retry"]), body=(
                 "A failing upstream was retried five times with no limit on the time it took.\n\n"
                 "- Three attempts instead of five.\n"
                 "- All of them together get 20 seconds."),
             reviewDecision="APPROVED", statusCheckRollup=[
                 check_run("build", "COMPLETED", "SUCCESS", "2026-11-17T15:08:20Z", "2026-11-17T15:10:30Z"),
                 check_run("lint", "COMPLETED", "SUCCESS", "2026-11-17T15:08:20Z", "2026-11-17T15:09:10Z"),
                 check_run("test", "COMPLETED", "SUCCESS", "2026-11-17T15:08:20Z", "2026-11-17T15:12:50Z")]),
        # Merged after main was merged into it on GitHub: its head there is
        # a merge commit the worktree never fetched.
        pull(44, "Count cache misses per locale", "MERGED", "feat/cache-metrics", "fixture",
             "2026-11-17T15:16:00Z", **reviewed(served, oids["main_after_35"], oids["metrics_merged"]), body=(
                 "Misses were counted by path alone, so a page missing in one language looked like it "
                 "missed in all of them.\n\nThey are now counted by path and locale."),
             mergedAt="2026-11-17T15:16:00Z", closedAt="2026-11-17T15:16:00Z",
             reviewDecision="APPROVED", mergeable="UNKNOWN", mergeStateStatus="UNKNOWN"),
        pull(35, "Drop the legacy cache flag", "MERGED", "chore/legacy-cache-flag", "fixture",
             "2026-11-17T14:55:00Z", **reviewed(served, oids["base"], oids["legacy"]), body=(
                 "The flag has been off for a release and nothing turned it back on.\n\n"
                 "This removes it, the cache it kept and its line in the notes."),
             mergedAt="2026-11-17T14:55:00Z", closedAt="2026-11-17T14:55:00Z",
             reviewDecision="APPROVED", mergeable="UNKNOWN", mergeStateStatus="UNKNOWN"),
        pull(29, "Read the locale from Accept-Language", "CLOSED", "fix/locale-header", "hubot",
             "2026-11-12T09:30:00Z", head="29" * 20, additions=9, deletions=3, changedFiles=2),
        pull(12, "Fall back to the default locale", "MERGED", "feat/locale-fallback", "octocat",
             "2026-11-10T16:45:00Z", head="12" * 20, additions=21, deletions=4, changedFiles=3,
             reviewDecision="APPROVED", mergeable="UNKNOWN", mergeStateStatus="UNKNOWN"),
        # Pushed to since, from octocat's fork, the head is not here.
        pull(47, "Page the archive by number", "OPEN", "octo/numbered-pages", "octocat",
             "2026-11-17T16:30:00Z", head="47" * 20, additions=9, deletions=0, changedFiles=2,
             reviewDecision="REVIEW_REQUIRED") if author_pushed else
        pull(47, "Page the archive by number", "OPEN", "octo/numbered-pages", "octocat",
             "2026-11-16T10:05:00Z", **reviewed(served, oids["base"], oids["pages"]),
             body="The archive is one page of every item. This shows 20 at a time, by page number.",
             reviewDecision="REVIEW_REQUIRED", statusCheckRollup=[
                 check_run("build", "COMPLETED", "SUCCESS", "2026-11-16T10:01:00Z", "2026-11-16T10:03:30Z"),
                 check_run("lint", "COMPLETED", "SUCCESS", "2026-11-16T10:01:00Z", "2026-11-16T10:02:10Z"),
                 check_run("test", "COMPLETED", "SUCCESS", "2026-11-16T10:01:00Z", "2026-11-16T10:04:50Z")]),
    ]


MERGED_TITLES = [
    "Trim the cache warmup", "Name the locale header constant", "Retry reads on a reset connection",
    "Log cache evictions at debug", "Share the clock between workers", "Bound the archive page size",
    "Drop the unused locale table", "Measure retry latency", "Split the cache module",
    "Document the retry budget", "Cap concurrent fetches", "Keep the default locale in config",
    "Rename the eviction policy", "Test the page boundaries", "Read the budget from settings",
    "Fold the duplicate key helpers", "Warm the cache per locale", "Report misses by route",
    "Guard against empty pages", "Tidy the retry errors",
]


def merged_pull_requests(oids, count):
    """`count` more merged pull requests, #100 onwards, for a long Work list."""
    pulls = []
    for index in range(count):
        number = 100 + index
        title = MERGED_TITLES[index % len(MERGED_TITLES)]
        pulls.append({
            "id": f"PR_fixture{number}", "number": number, "title": title, "body": "", "state": "MERGED",
            "isDraft": False, "headRefName": f"chore/tidy-{number}", "headRefOid": f"{number:040d}",
            "baseRefName": "main", "baseRefOid": oids["base"],
            "headRepositoryOwner": {"login": "octo-org"}, "headRepository": {"name": "fixture-app"},
            "author": {"login": "fixture"}, "createdAt": f"2026-11-1{index % 7}T12:00:00Z",
            "updatedAt": f"2026-11-1{index % 7}T12:{index:02d}:00Z",
            "mergedAt": f"2026-11-1{index % 7}T12:{index:02d}:00Z",
            "closedAt": f"2026-11-1{index % 7}T12:{index:02d}:00Z",
            "url": f"{REMOTE}/pull/{number}", "labels": [], "mergeable": "UNKNOWN",
            "mergeStateStatus": "UNKNOWN", "reviewDecision": "APPROVED", "statusCheckRollup": [],
            "additions": 3 + index * 7 % 40, "deletions": 1 + index * 3 % 17, "changedFiles": 1 + index % 5,
        })
    return pulls


def merge_frames(count):
    """The turn's calls that open and merge [`merged_pull_requests`]."""
    lines = []
    for number in range(100, 100 + count):
        for step, command, description, printed in (
                ("open", f"gh pr create --fill --head chore/tidy-{number}", "Open it", f"{REMOTE}/pull/{number}"),
                ("merge", f"gh pr merge {number} --squash", "Merge it",
                 f"✓ Squashed and merged pull request octo-org/fixture-app#{number}")):
            call = f"work-{step}-{number}-@TURN@"
            lines.append({"type": "assistant", "uuid": f"{call}-call", "message": {
                "id": f"{call}-call", "role": "assistant", "content": [{
                    "type": "tool_use", "id": call, "name": "Bash",
                    "input": {"command": command, "description": description}}]}})
            lines.append({"type": "user", "uuid": f"{call}-result", "message": {"role": "user", "content": [{
                "type": "tool_result", "tool_use_id": call, "is_error": False, "content": printed}]}})
    return lines


SURVEY_AREAS = [
    ("Sign-in and billing", (300, 297, 240, 238, 235)),
    ("Desktop startup", (294, 232, 291, 229, 226)),
    ("Archive accuracy", (288, 223, 220, 285, 217)),
    ("Settings and sale", (282, 279, 214, 211, 239)),
]


def survey_pull_requests(oids):
    """Ninety of other people's pull requests, newest first as GitHub lists
    them; every third older one has merged."""
    pulls = []
    for number in range(300, 210, -1):
        merged = number <= 250 and number % 3 == 0
        at = f"2026-11-{1 + (number - 211) // 6:02d}T{number % 24:02d}:00:00Z"
        pulls.append({
            "id": f"PR_fixture{number}", "number": number,
            "title": MERGED_TITLES[number % len(MERGED_TITLES)], "body": "",
            "state": "MERGED" if merged else "OPEN", "isDraft": False,
            "headRefName": f"hubot/change-{number}", "headRefOid": f"{number:040d}",
            "baseRefName": "main", "baseRefOid": oids["base"],
            "headRepositoryOwner": {"login": "octo-org"}, "headRepository": {"name": "fixture-app"},
            "author": {"login": "hubot"}, "createdAt": at, "updatedAt": at,
            **({"mergedAt": at, "closedAt": at} if merged else {}),
            "url": f"{REMOTE}/pull/{number}", "labels": [], "mergeable": "MERGEABLE",
            "mergeStateStatus": "CLEAN", "reviewDecision": None, "statusCheckRollup": [],
            "additions": number % 40, "deletions": number % 17, "changedFiles": 1 + number % 5,
        })
    return pulls


def survey_frames():
    rows = "\n".join(f"| {area} | {', '.join(f'#{number}' for number in numbers)} |"
                     for area, numbers in SURVEY_AREAS)
    text = ("Four reviewers are now covering 20 pull requests by area:\n\n"
            f"| Area | Pull requests |\n|---|---|\n{rows}\n\n"
            "I'll merge the clear ones as their reviews come in.")
    answer = {"type": "assistant", "uuid": "survey-answer-@TURN@", "message": {
        "id": "survey-answer-@TURN@", "role": "assistant", "content": [{"type": "text", "text": text}]}}
    result = {"type": "result", "uuid": "survey-result-@TURN@", "subtype": "success", "is_error": False}
    return "".join(json.dumps(line, ensure_ascii=False, separators=(",", ":")) + "\n"
                   for line in (answer, result, {"_end": True}))


def frames(project, oids, merged=0):
    template = (HERE / "conversation-work" / "frames.jsonl").read_text()
    replacements = {"@PROJECT@": str(project), "@RETRY_BASE@": oids["retry_base"][:7],
                    "@RETRY_HEAD@": oids["retry"][:7],
                    "@METRICS_BASE@": oids["base"][:7], "@METRICS_HEAD@": oids["metrics"][:7],
                    "@PAGES_HEAD@": oids["pages"][:7]}
    lines = []
    for line in template.splitlines():
        # Substituted in the decoded strings, so a path is escaped as JSON.
        def substitute(value):
            if isinstance(value, str):
                for placeholder, replacement in replacements.items():
                    value = value.replace(placeholder, replacement)
                return value
            if isinstance(value, list):
                return [substitute(item) for item in value]
            if isinstance(value, dict):
                return {key: substitute(item) for key, item in value.items()}
            return value
        frame = json.loads(line)
        lines.append(json.dumps(substitute(frame), ensure_ascii=False, separators=(",", ":")))
        if frame.get("uuid") == "work-legacy-merge-@TURN@-result":
            lines.extend(json.dumps(extra, ensure_ascii=False, separators=(",", ":"))
                         for extra in merge_frames(merged))
    return "\n".join(lines) + "\n"


def write(path, content):
    """Whole or not at all: the provider and forge read these on every call."""
    partial = path.with_name(path.name + ".next")
    partial.write_text(content)
    partial.replace(path)


def replay(claude, frames, prompt):
    """Has every turn replay `frames`, or only one whose prompt has `prompt`
    in it."""
    # Each turn is this program's while it is there, before any frames.
    work = claude / "fixture-work"
    every = claude / "fixture-frames.jsonl"
    if prompt is None:
        work.unlink(missing_ok=True)
        write(every, frames)
        return
    every.unlink(missing_ok=True)
    asked = claude / "fixture-work-frames.jsonl"
    write(asked, frames)
    # Its third argument is the turn's step. A turn it prints nothing for goes on
    # as without it.
    write(work, f'#!/bin/sh\nif [ "$3" = 1 ] && grep -qF -e {shlex.quote(prompt)}; then\n'
                f"    cat {shlex.quote(str(asked))}\nfi\n")
    work.chmod(0o755)


def main():
    require_fixture_home("HOME")
    arguments = sys.argv[1:]
    author_pushed = "--author-pushed" in arguments
    arguments = [argument for argument in arguments if argument != "--author-pushed"]
    survey = "--survey" in arguments
    arguments = [argument for argument in arguments if argument != "--survey"]
    merged = 0
    if "--merged" in arguments:
        at = arguments.index("--merged")
        if at + 1 >= len(arguments) or not arguments[at + 1].isdigit() or not 0 < int(arguments[at + 1]) <= 60:
            fail("--merged takes a count from 1 to 60")
        merged = int(arguments[at + 1])
        del arguments[at:at + 2]
    prompt = None
    if "--prompt" in arguments:
        at = arguments.index("--prompt")
        prompt = "".join(arguments[at + 1:at + 2])
        if not prompt.strip() or "\n" in prompt:
            fail("--prompt takes one line of the prompt")
        del arguments[at:at + 2]
    device = None
    # A name fixture-ssh.sh resolves, so never `..` or a path.
    if len(arguments) == 2 and arguments[0] == "--device" and re.fullmatch(r"[A-Za-z0-9_-]+", arguments[1]):
        device = arguments[1]
    elif arguments:
        fail(f"takes only --device NAME, --merged N, --prompt TEXT, --survey and --author-pushed; run it as: scripts/native-evidence env python3 {sys.argv[0]}")
    fixture = os.environ.get("CAGENTS_EVIDENCE_FIXTURE")
    if not fixture:
        fail("run it in a native-evidence fixture: scripts/native-evidence env python3 " + sys.argv[0])
    fixture = Path(fixture).resolve()
    # Never write provider or forge files except inside an evidence fixture's HOME.
    if not ((fixture / "bin").is_dir() and (fixture / "project" / ".git").exists()
            and (fixture / "home" / ".claude").is_dir() and Path.home().resolve() == fixture / "home"):
        fail(f"{fixture} is not a native-evidence fixture whose HOME is this one; start a session first")
    if device is None:
        home = fixture / "home"
        # As the app stores it: through the link to home/project, which it
        # shows as ~/project.
        project = (fixture / "project").resolve()
    else:
        # The device's own home, as fixture-ssh.sh gives its daemon.
        home = fixture / "devices" / device / "home"
        project = home / "project"
        if not home.is_dir():
            fail(f"{home} is not a fixture device's home")
        (home / ".claude").mkdir(exist_ok=True)
    # One forge answers this computer and its fixture devices alike.
    config = require_fixture_home("XDG_CONFIG_HOME", fixture / "home" / ".config")
    claude = require_fixture_home("CLAUDE_CONFIG_DIR", home / ".claude")
    if not (project / ".git").exists():
        project.mkdir(exist_ok=True)
        git(project, "init", "--quiet", "--initial-branch=main")
        git(project, "commit", "--quiet", "--allow-empty", "--message", "Fixture project",
            date="2026-11-17T13:00:00Z")
    oids = prepare_worktrees(project)
    config.mkdir(exist_ok=True)
    # The switch goes on before the remote appears: a failed read while the
    # remote is there makes the app wait before asking again.
    (config / "fixture-forge").touch()
    served, oids = serve(project, oids)
    seeds = pull_requests(served, oids, author_pushed) + merged_pull_requests(oids, merged)
    if survey:
        seeds = survey_pull_requests(oids) + seeds
    write(config / "fixture-forge-prs.json", json.dumps(seeds, indent=1) + "\n")
    if "origin" not in git(project, "remote").split():
        git(project, "remote", "add", "origin", REMOTE)
    replay(claude, survey_frames() if survey else frames(project, oids, merged), prompt)
    print(json.dumps({"project": str(project),
                      "worktrees": sorted(str(path) for path in (project / ".worktrees").iterdir())}))


if __name__ == "__main__":
    main()
