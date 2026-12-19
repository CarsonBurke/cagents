#!/usr/bin/python3
"""Give a native-evidence fixture a chat whose agent means another repository's #339.

Run it in a session's fixture, then start a Claude chat in the project:
    scripts/native-evidence env python3 tests/fixtures/pull-request-reference-scope.py

It gives the project the remote https://github.com/octo-org/fixture-app,
seeds the offline forge with that repository's open #339 and #340 and with
octo-org/gh-stats#338 and #339, and writes home/.claude/fixture-frames.jsonl.
The next Claude turn then replays a conversation that

- names the chat's own #340 by number, in a message about nothing else;
- runs `gh pr view 339 -R octo-org/gh-stats`;
- reports, in a bullet list naming octo-org/gh-stats#338, that the REST
  filter ignores co-authors "as #339's own caveats say", meaning the
  gh-stats pull request, not the chat repository's #339.

With --tool-only, the report names no other repository, so only the tool
call says which #339 it means, and the turn waits 15 seconds before it
starts, so the inspector can be closed before it lists the conversation:
    scripts/native-evidence env python3 tests/fixtures/pull-request-reference-scope.py --tool-only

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

import json
import os
import subprocess

OWN = "octo-org/fixture-app"
OTHER = "octo-org/gh-stats"


def fail(message):
    print(f"pull-request-reference-scope: {message}", file=sys.stderr)
    raise SystemExit(2)


def pull(repository, number, title, author, updated):
    """A seed in the shape `gh pr list --json` prints; see fixture-gh.sh."""
    owner, name = repository.split("/")
    return {
        "id": f"PR_{name}{number}", "number": number, "title": title, "body": "", "state": "OPEN",
        "isDraft": False, "headRefName": f"topic-{number}", "headRefOid": str(number) * 10,
        "baseRefName": "main", "baseRefOid": "0" * 40,
        "headRepositoryOwner": {"login": owner}, "headRepository": {"name": name},
        "author": {"login": author}, "createdAt": updated, "updatedAt": updated,
        "url": f"https://github.com/{repository}/pull/{number}", "labels": [],
        "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN", "reviewDecision": None,
        "statusCheckRollup": [], "additions": 4, "deletions": 4, "changedFiles": 1,
    }


PULL_REQUESTS = [
    pull(OWN, 339, "Update dependency aws-amplify to v4", "renovate", "2026-11-20T09:00:00Z"),
    pull(OWN, 340, "Count contributors per release", "fixture", "2026-11-21T09:00:00Z"),
    pull(OTHER, 338, "Page through the commits API", "octocat", "2026-11-18T09:00:00Z"),
    pull(OTHER, 339, "Count co-authored commits", "octocat", "2026-11-19T09:00:00Z"),
]


def text(uuid, body):
    return {"type": "assistant", "uuid": f"{uuid}-@TURN@",
            "message": {"id": f"{uuid}-@TURN@", "role": "assistant",
                        "content": [{"type": "text", "text": body}]}}


VIEW_OUTPUT = (
    "title:\tCount co-authored commits\nstate:\tOPEN\nauthor:\toctocat\nnumber:\t339\n"
    f"url:\thttps://github.com/{OTHER}/pull/339\n--\n"
    "Counts commits by their Co-authored-by trailers as well.\n\n"
    "Caveat: the REST commits?author= filter matches only a commit's author, so "
    "co-authors are counted from the trailers instead.")


def frames(tool_only):
    return [{"_sleep": 15}] * tool_only + [
        text("scope-plan", "#340 needs co-authors counted too, so I'll check how the upstream "
                           "counter treats them first."),
        {"type": "assistant", "uuid": "scope-view-@TURN@-call",
         "message": {"id": "scope-view-@TURN@-call", "role": "assistant",
                     "content": [{"type": "tool_use", "id": "scope-view-@TURN@", "name": "Bash",
                                  "input": {"command": f"gh pr view 339 -R {OTHER}",
                                            "description": "Read the upstream pull request"}}]}},
        {"type": "user", "uuid": "scope-view-@TURN@-result",
         "message": {"role": "user",
                     "content": [{"type": "tool_result", "tool_use_id": "scope-view-@TURN@",
                                  "is_error": False, "content": VIEW_OUTPUT}]}},
        text("scope-findings",
             "What I found upstream:\n\n"
             + ("- The upstream counter pages through the commits API, 100 at a time.\n" if tool_only
                else f"- {OTHER}#338 pages through the commits API, 100 at a time.\n")
             + "- The REST `commits?author=` filter ignores co-authors, as #339's own caveats say.\n"
             "- So co-authors have to be read from the `Co-authored-by` trailers."),
    ]


def write(path, content):
    """Whole or not at all: the provider and forge read these on every call."""
    partial = path.with_name(path.name + ".next")
    partial.write_text(content)
    partial.replace(path)


def main():
    if sys.argv[1:] not in ([], ["--tool-only"]):
        fail(f"takes only --tool-only; run it as: scripts/native-evidence env python3 {sys.argv[0]}")
    tool_only = sys.argv[1:] == ["--tool-only"]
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
    write(config / "fixture-forge-prs.json", json.dumps(PULL_REQUESTS, indent=1) + "\n")
    remotes = subprocess.run(["git", "-C", str(project), "remote"], check=True,
                             stdout=subprocess.PIPE, text=True).stdout.split()
    if "origin" not in remotes:
        subprocess.run(["git", "-C", str(project), "remote", "add", "origin",
                        f"https://github.com/{OWN}"], check=True)
    write(claude / "fixture-frames.jsonl",
          "".join(json.dumps(frame, ensure_ascii=False, separators=(",", ":")) + "\n" for frame in frames(tool_only)))
    print(json.dumps({"project": str(project)}))


if __name__ == "__main__":
    main()
