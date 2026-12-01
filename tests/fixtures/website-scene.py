#!/usr/bin/python3
"""Provider homes for the website screenshots (tests/fixtures/website-scene.sh).

    website-scene.py homes ROOT

writes, under the native-evidence fixture ROOT, three signed-in Claude Code
homes and one Codex home with invented example.test logins, their scripted
replies and terminal turns, and usage allowances. Each reset time counts from now, so captures
taken within a minute or two of each other, such as the dark and light frames
of one scene, show the same remaining time. Run it at the start of each
session, just before capturing.

    website-scene.py regression-turn ROOT WORKTREE

points the Codex turn's commands at WORKTREE, the checkout its chat runs in.

    website-scene.py code ROOT

commits a realistic src/api.rs to acme-api's feat-webhook-retries worktree,
once, and rewrites it with uncommitted work in a few hunks: an empty-cart
total and webhook retries with backoff. The editor and the review show it.

    website-scene.py board ROOT

spreads the website seed's worktrees across the Work board. Each gets a commit
of its own, dated so the board derives its column, and its uncommitted files
are dated the same; some get an open, draft or approved pull request on the
offline forge. Run it after the session starts, since restoring the seed
dates every file then. The board shows the pull requests within seconds.

    website-scene.py labels ROOT

names the accounts, after `cagents account link` has registered the linked
ones, as a reader would in the Accounts page: LABELS gives each linked
home's name and SYSTEM_LABELS each provider's own login's. It edits the
fixture's accounts.toml under its lock, as every window does, so
`cagents ls` lists them by name rather than by key alone.

    website-scene.py automation ROOT PROJECT NAME

prints one of the scene's saved automations in PROJECT as the JSON definition
`cagents automation create` reads: `triage`, a weekday-morning triage of new
issues, or `dependencies`, a weekly dependency check. Their times come from
AUTOMATIONS; it refuses one due within an hour of now, so neither runs
during a capture.

Nothing here reaches the network or a real provider home.
"""

import sys
from pathlib import Path

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts"))
from fixture_home import require_fixture_home

import datetime
import fcntl
import json
import re
import os
import subprocess
import time
import tomllib
import zoneinfo

DATA = Path(__file__).resolve().parent / "website-scene"
MINUTE = 60
HOUR = 60 * MINUTE
DAY = 24 * HOUR

# Home, login, plan, five-hour and weekly use in percent, and the time left
# until each window resets, in seconds. Personal is Claude Code's own login.
CLAUDE = (
    (".claude", "personal@example.test", "max", 18, 41, HOUR + 26 * 60, 2 * DAY + 20 * HOUR),
    ("claude-work", "work@example.test", "team", 64, 72, HOUR + 26 * 60, 2 * DAY + 20 * HOUR),
    ("claude-side", "side-project@example.test", "pro", 3, 12, HOUR + 26 * 60, 2 * DAY + 20 * HOUR),
)
# The chat each Claude home answers, as its scripted reply and tool calls.
REPLIES = {
    ".claude": ("token-fix-reply.md", "token-fix-tools.jsonl"),
    "claude-work": ("empty-cart-reply.md", None),
}
# The names the reader gave the linked homes and each provider's own login,
# so `cagents ls` names every account by its label. Labels differ across
# providers too: two that read the same would each keep their key beside them.
LABELS = {"claude-work": "Work", "claude-side": "Side project"}
SYSTEM_LABELS = {"claude": "Personal", "codex": "ChatGPT"}
CODEX = ("personal@example.test", 22, 35, 44 * 60, 3 * DAY + 22 * HOUR)
# Long enough to see the turn arrive, short enough that it has finished, with
# no interrupt in its history, before the scene hands it to a terminal.
FIRST_TURN_SECONDS = 3


# The Work board's cards, by project and worktree: how long ago their last
# local change was, in seconds, and their pull request as (number, title,
# draft, approved), or None. The board shows Active within three hours, Stale
# after seven days, and otherwise In review for a ready pull request and In
# progress for the rest. acme-api's feat-webhook-retries keeps the seed's
# fresh changes, for the review, and stays Active.
BOARD = {
    "acme-api": {
        "feat-webhook-retries": (2 * HOUR + 40 * MINUTE, None),
        "feat-rate-limits": (20 * HOUR, (142, "Rate-limit the public API per token", False, True)),
        "feat-dark-mode": (5 * HOUR, (137, "Add a dark theme to the admin pages", False, False)),
        "feat-audit-export": (2 * HOUR + 10 * MINUTE, None),
        "feat-search-facets": (DAY + 6 * HOUR, (139, "Facet search results by status and owner", True, False)),
        "feat-bulk-import": (9 * DAY, None),
        "docs-runbook": (16 * DAY, None),
    },
    "billing-service": {
        "feat-webhook-retries": (2 * DAY, (88, "Retry failed webhooks with backoff", False, True)),
        "feat-dark-mode": (HOUR + 30 * MINUTE, None),
        "docs-runbook": (12 * DAY, None),
    },
    "ml-pipeline": {
        "feat-webhook-retries": (3 * DAY, (51, "Notify the scheduler when a job's webhook fails", False, False)),
        "feat-dark-mode": (DAY + 2 * HOUR, None),
    },
    "mobile-app": {
        "feat-dark-mode": (6 * HOUR, (64, "Follow the system theme on iOS and Android", False, False)),
        "feat-webhook-retries": (18 * DAY, None),
    },
    "web-dashboard": {
        "feat-dark-mode": (2 * DAY, (203, "Dark mode for charts and tables", True, False)),
        "feat-webhook-retries": (10 * DAY, None),
    },
    "docs-site": {"feat-dark-mode": (3 * DAY + 4 * HOUR, None)},
    "infra": {"feat-dark-mode": (21 * DAY, None)},
}
# The Automations dialog's saved automations: name, prompt, schedule pattern
# and timezone. An enabled schedule runs whenever its time comes, so
# automation() refuses to print one due within the hour.
AUTOMATIONS = {
    "triage": ("Weekday issue triage",
               "Triage the issues opened since yesterday: label each one, link duplicates, "
               "and list anything that needs a person today.",
               {"weekdays": {"hour": 8, "minute": 30}}, "America/New_York"),
    "dependencies": ("Weekly dependency check",
                     "Check for outdated and vulnerable dependencies, update the safe ones on a branch, "
                     "and run the tests.",
                     {"weekly": {"weekday": 5, "hour": 16, "minute": 0}}, "America/New_York"),
}
GIT_ENVIRONMENT = {
    "GIT_CONFIG_GLOBAL": "/dev/null",
    "GIT_CONFIG_NOSYSTEM": "1",
    "GIT_AUTHOR_NAME": "Fixture",
    "GIT_AUTHOR_EMAIL": "fixture@example.invalid",
    "GIT_COMMITTER_NAME": "Fixture",
    "GIT_COMMITTER_EMAIL": "fixture@example.invalid",
}


def write(path, text):
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    temporary = path.with_name(f".{path.name}.tmp")
    temporary.write_text(text)
    temporary.replace(path)


def write_json(path, value):
    write(path, json.dumps(value, indent=1) + "\n")


def iso(epoch):
    return datetime.datetime.fromtimestamp(epoch, datetime.timezone.utc).isoformat()


def claude_usage(plan, session, weekly, session_left, weekly_left, now):
    usage = json.loads((DATA / "claude-usage.json").read_text())
    usage["subscription_type"] = plan
    limits = usage["rate_limits"]
    for key, percent, left in (("five_hour", session, session_left), ("seven_day", weekly, weekly_left)):
        limits[key]["utilization"] = percent
        limits[key]["resets_at"] = iso(now + left)
    for limit in limits["limits"]:
        window = (session, session_left) if limit["group"] == "session" else (weekly, weekly_left)
        if limit["kind"] != "weekly_scoped":
            limit["percent"] = window[0]
        limit["resets_at"] = iso(now + window[1])
    return usage


def codex_rate_limits(used_session, used_weekly, session_left, weekly_left, now):
    limits = json.loads((DATA / "codex-rate-limits.json").read_text())
    for window in (limits["rateLimits"], *limits["rateLimitsByLimitId"].values()):
        for key, used, left in (("primary", used_session, session_left),
                                ("secondary", used_weekly, weekly_left)):
            if window.get(key):
                if window["limitId"] == "codex":
                    window[key]["usedPercent"] = used
                window[key]["resetsAt"] = now + left
    return limits


def homes(root):
    now = int(time.time())
    # Checked before creating the account homes inside it.
    base = require_fixture_home("HOME", Path(root) / "home")
    for name, email, plan, session, weekly, session_left, weekly_left in CLAUDE:
        home = base / name
        home.mkdir(mode=0o700, parents=True, exist_ok=True)
        require_fixture_home("CLAUDE_CONFIG_DIR", home)
        write_json(home / "fixture-auth-status.json", {
            "loggedIn": True, "authMethod": "claude.ai", "apiProvider": "firstParty",
            "email": email, "subscriptionType": plan})
        write_json(home / "fixture-usage.json",
                   claude_usage(plan, session, weekly, session_left, weekly_left, now))
        write(home / "fixture-first-turn-seconds", f"{FIRST_TURN_SECONDS}\n")
        write(home / "fixture-models.json", (DATA / "claude-models.json").read_text())
        # The turns the terminals scene's Claude Code panes are busy with.
        write(home / "fixture-terminal-turns.json", (DATA / "claude-terminal-turns.json").read_text())
        reply, tools = REPLIES.get(name, (None, None))
        for source, target in ((reply, "fixture-reply.md"), (tools, "fixture-tools.jsonl")):
            if source:
                write(home / target, (DATA / source).read_text())
            else:
                (home / target).unlink(missing_ok=True)
    codex = base / ".codex"
    codex.mkdir(mode=0o700, parents=True, exist_ok=True)
    require_fixture_home("CODEX_HOME", codex)
    email, *rates = CODEX
    write(codex / "fixture-account-email", f"{email}\n")
    write_json(codex / "fixture-rate-limits.json", codex_rate_limits(*rates, now))
    write(codex / "fixture-models.json", (DATA / "codex-models.json").read_text())
    write(codex / "fixture-terminal-turns.json", (DATA / "codex-terminal-turns.json").read_text())
    # The offline GitHub, so projects show their owners' avatars and the Work
    # board its pull requests. The app reads avatars once, as it starts.
    write(base / ".config" / "fixture-forge", "")


def labels(root):
    root = Path(root)
    config = require_fixture_home("fixture config", root / "config" / "cagents-development")
    path = config / "accounts.toml"
    homes = {str(require_fixture_home("HOME", root / "home") / home): label
             for home, label in LABELS.items()}
    with open(config / "accounts.toml.lock", "a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        text = path.read_text()
        tables = re.split(r"(?m)^(?=\[\[account\]\]\n)", text)
        named = set()
        for index, table in enumerate(tables):
            home = re.search(r'(?m)^linked_home = "(.*)"\n', table)
            if not home or home[1] not in homes:
                continue
            table = re.sub(r"(?m)^label = .*\n", "", table)
            end = re.search(r'(?m)^linked_home = ".*"\n', table).end()
            tables[index] = table[:end] + f"label = {json.dumps(homes[home[1]])}\n" + table[end:]
            named.add(home[1])
        if missing := sorted(homes.keys() - named):
            raise SystemExit(f"website-scene.py: link {', '.join(missing)} before naming it")
        # The system accounts' names live in one table before the accounts.
        head = tables[0]
        section = re.search(r"(?ms)^\[system_labels\]\n(.*?)(?=^\[|\Z)", head)
        names = {} if not section else {
            key: value for key, value in
            re.findall(r'(?m)^(\w+) = (".*")$', section[1])}
        names.update({key: json.dumps(label) for key, label in SYSTEM_LABELS.items()})
        table = "[system_labels]\n" + "".join(
            f"{key} = {value}\n" for key, value in sorted(names.items())) + "\n"
        if section:
            head = head[:section.start()] + table + head[section.end():]
        else:
            head = head.rstrip("\n") + ("\n\n" if head.strip() else "") + table
        tables[0] = head
        text = "".join(tables)
        revision = re.search(r"(?m)^revision = (\d+)$", text)
        text = (text[:revision.start(1)] + str(int(revision[1]) + 1) + text[revision.end(1):]
                if revision else f"revision = 1\n{text}")
        tomllib.loads(text)  # Refuse to write what no reader would take.
        temporary = path.with_name(f".accounts.toml.{os.getpid()}")
        try:
            descriptor = os.open(temporary, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
            with os.fdopen(descriptor, "w") as file:
                file.write(text)
                file.flush()
                os.fsync(file.fileno())
            temporary.replace(path)
        finally:
            temporary.unlink(missing_ok=True)


def regression_turn(root, worktree):
    codex = require_fixture_home("CODEX_HOME", Path(root) / "home/.codex")
    turn = json.loads((DATA / "regression-test-turn.json").read_text())
    for item in turn["items"]:
        if item.get("cwd") == "@WORKTREE@":
            item["cwd"] = str(worktree)
    write_json(codex / "fixture-turn.json", turn)


def git(directory, *arguments, at=None):
    environment = {**os.environ, **GIT_ENVIRONMENT}
    if at is not None:
        environment |= {"GIT_AUTHOR_DATE": f"@{at} +0000", "GIT_COMMITTER_DATE": f"@{at} +0000"}
    return subprocess.run(["git", "-C", str(directory), *arguments], env=environment, check=True,
                          stdout=subprocess.PIPE, text=True).stdout.rstrip("\n")


def stamp(epoch):
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(epoch))


def code(root):
    """Gives feat-webhook-retries a realistic src/api.rs: a committed version,
    and uncommitted work on it in a few hunks, for the editor and the review."""
    project = BOARD["acme-api"]
    worktree = require_fixture_home(
        "fixture project", Path(root) / "home/projects/acme-api/.worktrees/feat-webhook-retries")
    source = worktree / "src/api.rs"
    message = "Announce placed orders to webhook endpoints"
    if git(worktree, "log", "-1", "--format=%s") != message:
        write(source, (DATA / "api-committed.rs").read_text())
        git(worktree, "add", "--", "src/api.rs")
        git(worktree, "commit", "--quiet", "--message", message,
            at=int(time.time()) - project["feat-webhook-retries"][0])
    write(source, (DATA / "api-working.rs").read_text())


def board(root):
    now = int(time.time())
    root = Path(root)
    seeds = []
    for project, worktrees in BOARD.items():
        checkout = require_fixture_home("fixture project", root / "home" / "projects" / project)
        remote = git(checkout, "remote").split()
        repository = None
        if remote:
            url = git(checkout, "remote", "get-url", "origin").removesuffix(".git")
            repository = url.removeprefix("https://github.com/")
        for slug, (age, pull_request) in worktrees.items():
            worktree = checkout / ".worktrees" / slug
            at = now - age
            if git(worktree, "rev-list", "--count", "main..HEAD") == "0":
                note = worktree / "notes" / f"{slug}.md"
                write(note, f"# {slug.replace('-', ' ').capitalize()}\n")
                git(worktree, "add", "--", str(note.relative_to(worktree)))
                git(worktree, "commit", "--quiet", "--message", f"Start {slug}", at=at)
            # Uncommitted files count by their own times, and so do the
            # untracked directories that hold them.
            for entry in git(worktree, "status", "--porcelain", "-z", "--untracked-files=all").split("\0"):
                if not entry:
                    continue
                path = worktree / entry[3:]
                while path != worktree:
                    os.utime(path, (at, at))
                    path = path.parent
            if pull_request and repository:
                number, title, draft, approved = pull_request
                updated = stamp(at)
                seeds.append({
                    "id": f"PR_{project}{number}", "number": number, "title": title, "body": "",
                    "state": "OPEN", "isDraft": draft, "headRefName": slug,
                    "headRefOid": git(worktree, "rev-parse", "HEAD"), "baseRefName": "main",
                    "headRepositoryOwner": {"login": repository.split("/")[0]},
                    "headRepository": {"name": repository.split("/")[1]},
                    "author": {"login": "fixture"}, "createdAt": updated, "updatedAt": updated,
                    "url": f"https://github.com/{repository}/pull/{number}", "labels": [],
                    "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN",
                    "reviewDecision": "APPROVED" if approved else None,
                    "statusCheckRollup": [{
                        "__typename": "CheckRun", "name": "test", "workflowName": "CI",
                        "status": "COMPLETED", "conclusion": "SUCCESS", "startedAt": updated,
                        "completedAt": updated, "detailsUrl": f"https://github.com/{repository}/actions"}],
                    "additions": 40 + number % 50, "deletions": 3 + number % 17, "changedFiles": 2 + number % 5})
    write_json(root / "home" / ".config" / "fixture-forge-prs.json", seeds)


def automation(root, project, name):
    require_fixture_home("fixture project", Path(project))
    title, prompt, pattern, timezone = AUTOMATIONS[name]
    (when,) = pattern.values()
    local = datetime.datetime.now(zoneinfo.ZoneInfo(timezone))
    scheduled = local.replace(hour=when["hour"], minute=when["minute"], second=0, microsecond=0)
    # Monday is 1, as the schedule numbers it.
    days = range(1, 6) if "weekdays" in pattern else [when.get("weekday", local.isoweekday())]
    if local.isoweekday() in days and abs((scheduled - local).total_seconds()) < HOUR:
        raise SystemExit(f"website-scene.py: {title} is due within the hour; capture later")
    print(json.dumps({
        "name": title, "prompt": prompt,
        "agent": {"provider": "Claude", "account": None,
                  "target": {"repository": project, "directory": project, "channel": None},
                  "surface": "Chat", "model": None, "permission_mode": None},
        "schedule": {"pattern": pattern, "timezone": timezone},
        "session_mode": "fresh", "precheck": None}))


def main():
    match sys.argv[1:]:
        case ["homes", root]:
            homes(root)
        case ["regression-turn", root, worktree]:
            regression_turn(root, worktree)
        case ["board", root]:
            board(root)
        case ["code", root]:
            code(root)
        case ["labels", root]:
            labels(root)
        case ["automation", root, project, name] if name in AUTOMATIONS:
            automation(root, project, name)
        case _:
            print(__doc__.strip(), file=sys.stderr)
            raise SystemExit(2)


if __name__ == "__main__":
    main()
