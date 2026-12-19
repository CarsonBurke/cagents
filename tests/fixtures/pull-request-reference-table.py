#!/usr/bin/python3
"""Give a native-evidence fixture a chat whose agent reports a table of many pull requests.

Run it in a session's fixture, then start a Claude chat in the project:
    scripts/native-evidence env python3 tests/fixtures/pull-request-reference-table.py

It gives the project the remote https://github.com/octo-org/fixture-app and
seeds the offline forge with 400 of that repository's pull requests,
#15500 to #15899, newest first. The project's sidebar listing shows only
the newest fifty open and fifty in any state, so the pull requests the
table names, #15700 to #15835, are ones only a lookup finds, as in a large
repository a day or two later. It writes home/.claude/fixture-frames.jsonl,
so the next Claude turn replays an answer with a worktree table whose PR
column names 42 pull requests by bare number, some as chains such as
`#15829 → #15830 → #15824`, and leaves some rows' PR cell empty.

--delay SECONDS makes every gh answer wait that long, standing in for
GitHub's latency on a large repository; 1 is typical of `gh pr view` there.
--trace records each gh call, by second and operation, in
home/.config/fixture-forge-requests.tsv.

Every Claude turn in the fixture replays the same frames until
fixture-frames.jsonl is removed. Nothing here reaches the network or a real
provider home.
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
import json
import os
import subprocess

OWN = "octo-org/fixture-app"
FIRST, LAST = 15500, 15899
STATES = ["MERGED", "MERGED", "OPEN", "MERGED", "CLOSED", "MERGED", "OPEN"]
TOPICS = ["cache", "retry", "locale", "metrics", "sidebar", "release", "auth", "search"]


def fail(message):
    print(f"pull-request-reference-table: {message}", file=sys.stderr)
    raise SystemExit(2)


def pull(number):
    """A seed in the shape `gh pr list --json` prints; see fixture-gh.sh."""
    owner, name = OWN.split("/")
    state = STATES[number % len(STATES)]
    minute = number - FIRST
    updated = f"2026-12-0{1 + minute // 1440}T{minute // 60 % 24:02}:{minute % 60:02}:00Z"
    topic = TOPICS[number % len(TOPICS)]
    return {
        "id": f"PR_{name}{number}", "number": number,
        "title": f"Tighten the {topic} path for change {number}", "body": "", "state": state,
        "isDraft": False, "headRefName": f"{topic}-{number}", "headRefOid": f"{number:040x}",
        "baseRefName": "main", "baseRefOid": "0" * 40,
        "headRepositoryOwner": {"login": owner}, "headRepository": {"name": name},
        "author": {"login": "fixture"}, "createdAt": updated, "updatedAt": updated,
        "mergedAt": updated if state == "MERGED" else None,
        "closedAt": updated if state != "OPEN" else None,
        "url": f"https://github.com/{OWN}/pull/{number}", "labels": [],
        "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN", "reviewDecision": None,
        "statusCheckRollup": [], "additions": 12, "deletions": 3, "changedFiles": 2,
    }


# Each worktree's pull requests, oldest first as an agent would chain them;
# an empty list leaves the row's cell empty.
ROWS = [
    ("cache-key", "Fixing", [15829, 15830, 15824]),
    ("retry-budget", "Waiting on review", []),
    ("locale-notes", "Idle", []),
    ("metrics-export", "Merged", [15835]),
    ("sidebar-order", "Rebasing", []),
    ("release-notes", "Merged", [15823]),
    ("auth-refresh", "Blocked on CI", []),
    ("search-index", "Merged", [15822]),
    ("cache-warmup", "Idle", []),
    ("retry-jitter", "Merged", [15805, 15816]),
]
# Further rows, so the table names more pull requests than one lookup pass
# used to read and more than the old limit on mentions looked up.
for index, number in enumerate(range(15700, 15800, 3)):
    chain = [number, number + 1] if index % 4 == 0 else [number]
    ROWS.append((f"{TOPICS[index % len(TOPICS)]}-{index}", ["Merged", "Open", "Idle"][index % 3],
                 chain if index % 5 != 2 else []))


def table():
    lines = ["Here is where every worktree stands:", "", "| Worktree | Status | PR |", "| --- | --- | --- |"]
    for worktree, status, chain in ROWS:
        lines.append(f"| `{worktree}` | {status} | {' → '.join(f'#{n}' for n in chain)} |")
    lines += ["", "The merged ones can be removed once their branches are deleted."]
    return "\n".join(lines)


def named():
    return sorted({number for _, _, chain in ROWS for number in chain})


def frames():
    return [{"type": "assistant", "uuid": "table-@TURN@",
             "message": {"id": "table-@TURN@", "role": "assistant",
                         "content": [{"type": "text", "text": table()}]}}]


def write(path, content):
    """Whole or not at all: the provider and forge read these on every call."""
    partial = path.with_name(path.name + ".next")
    partial.write_text(content)
    partial.replace(path)


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--delay", type=float, help="seconds every gh answer waits")
    parser.add_argument("--trace", action="store_true", help="record each gh call")
    arguments = parser.parse_args()
    if not os.environ.get("CAGENTS_EVIDENCE_FIXTURE"):
        fail("run it in a native-evidence fixture: scripts/native-evidence env python3 " + sys.argv[0])
    fixture = require_fixture_home("CAGENTS_EVIDENCE_FIXTURE")
    require_fixture_home("HOME")
    # As the app stores it: through the link to home/project.
    project = (fixture / "project").resolve()
    home = fixture / "home"
    # Never write provider or forge files except inside an evidence fixture's HOME.
    if not ((fixture / "bin").is_dir() and (project / ".git").exists() and (home / ".claude").is_dir()
            and Path.home().resolve() == home):
        fail(f"{fixture} is not a native-evidence fixture whose HOME is this one; start a session first")
    config = require_fixture_home("XDG_CONFIG_HOME", home / ".config")
    claude = require_fixture_home("CLAUDE_CONFIG_DIR", home / ".claude")
    config.mkdir(exist_ok=True)
    # The switch goes on before the remote appears: a failed read while the
    # remote is there makes the app wait before asking again.
    (config / "fixture-forge").touch()
    seeds = [pull(number) for number in range(LAST, FIRST - 1, -1)]
    write(config / "fixture-forge-prs.json", json.dumps(seeds, indent=1) + "\n")
    delay = config / "fixture-forge-delay"
    if arguments.delay is not None:
        write(delay, f"{arguments.delay}\n")
    elif delay.exists():
        delay.unlink()
    trace = config / "fixture-forge-trace"
    if arguments.trace:
        trace.touch()
    elif trace.exists():
        trace.unlink()
    remotes = subprocess.run(["git", "-C", str(project), "remote"], check=True,
                             stdout=subprocess.PIPE, text=True).stdout.split()
    if "origin" not in remotes:
        subprocess.run(["git", "-C", str(project), "remote", "add", "origin",
                        f"https://github.com/{OWN}"], check=True)
    write(claude / "fixture-frames.jsonl",
          "".join(json.dumps(frame, ensure_ascii=False, separators=(",", ":")) + "\n" for frame in frames()))
    print(json.dumps({"project": str(project), "named": len(named()), "rows": len(ROWS)}))


if __name__ == "__main__":
    main()
