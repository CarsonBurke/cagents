#!/usr/bin/python3
"""Hand over ten things, close the app, and see what is left in the morning.

Runs cagents' whole path from "do these ten" to ten merged pull requests
against private stand-ins, and counts what it cost the person:

    tests/fixtures/factory-day.py run --binaries DIR \\
        [--restart update|crash|killed|reboot] [--surface chat|terminal] \\
        [--limits CALLER,TOTAL] [--night SECONDS] [--patience SECONDS] \\
        [--root DIR] [--keep]
    tests/fixtures/factory-day.py run --binaries DIR \\
        --accounts one-by-one|at-once [--surface chat|terminal] [--root DIR] [--keep]
    tests/fixtures/factory-day.py run --binaries DIR \\
        --steward [--restart update|crash|killed|reboot] [--out one|every] \\
        [--night SECONDS] [--root DIR] [--keep]

--accounts is another day: how cagents spreads ten things over three accounts. See
"Spreading work over accounts" below. --steward is a third: an automation of the
person's works through ten marked items. See "Working through the steward queue".

--surface terminal hands every thing to an agent in a terminal, whose console has to
come back where its work goes on. `consoles` then counts those running for each thing,
before the restart, once work went on after it, and in the morning: one for each at
work, and never two.

DIR holds a matched `cagents` and `cagentsd`. No window opens: closing the app
leaves the daemon doing exactly what this one does. It needs Linux, bwrap and a
person's shell, such as plain `ssh`; it refuses a cagents agent's.

Under a private root (a new directory in /var/tmp unless --root names one) it
makes an invented repository, `octo-org/atlas`, whose pushes go to a bare
repository beside it, and installs the offline Claude (chat-composer-claude.sh)
and GitHub (fixture-gh.sh). This file is also each Claude's `fixture-work`: it
really adds a worktree, commits, pushes and opens the pull request, one step at
a time, reading how far it got from Git. So an agent told to go on goes on, as
a real one does, and one started twice for a thing shows up twice.

The day, with two Claude accounts, the first of which is the default (one thing
is handed to the second, so that the restart finds it at work):

  1. The person hands over ten things, one command each: three plain ones, two
     that change the same line, one whose check will fail, one whose check
     fails because main broke it, one a reviewer refuses on GitHub, one that an
     agent refuses in a comment, as scripts/record-review writes it, and one
     that needs an answer only the person has. What is refused for want of a
     slot is handed over again once there is one.
  2. Seven open their pull requests. One asks its question.
  3. The first account runs out: two are in the middle of their work.
  4. Two checks fail, one of them on main too, and two reviewers say no.
  5. While one works and one waits for its answer, the daemon restarts for an
     update, or is killed (`crash`), or its agents are killed with it (`killed`),
     or the computer boots again (`reboot`).
  6. The night passes: --night bounds how long cagents has to see to what is
     wrong by itself. With no window open it reads GitHub every ten minutes.
  7. In the morning the person reads what cagents says about each, then does
     the least that gets each merged, with the commands cagents has. What
     cagents shows nothing against is merged. Main is well again by then.

It prints one JSON object: each thing's story and four numbers.

  accounted_for      of ten, how many cagents itself tells the truth about
                     after the restart: what state it is in and, if it
                     stopped, why
  launched_twice     things more than one conversation worked on, or whose task
                     was given to a provider more than once
  decisions_lost     the question and the two reviewers' "no": each lost when
                     cagents doesn't show it as something to decide or act on
  stepped_in         what the person did after handing over, except answering
                     the question once and merging, which are theirs to do

`stepped_in_for` lists each of those with its reason. What fewer steps cost is
beside them: `turns`, every turn an agent started, and `sent`, those that
cagents began with words of its own. `sent_for_main` counts the ones about the
check that main broke, which should be none. `night` is how many seconds the
night lasted.

Spreading work over accounts
----------------------------

With --accounts, ten plain things are handed over with Claude's account on Automatic,
each once the one before it is at work (`one-by-one`), or all together (`at-once`):

  soon     its week resets in 20 hours, with 32% left
  helpers  each agent on it starts eight helpers, which spend as much as it does
  old      was last read nine hours ago, at 5% used, and can't be read again; really
           40% of its week is used

Each account also has a reset that a person could spend. What work costs is this
script's own rule, as no provider is asked: an agent or a helper uses 3% of a
session and 0.3% of a week in an hour, and each thing is 20 hours' work. cagents isn't
told, and has only the readings, as for an account it hasn't seen work on before.

Two hours' work is then added to every account's usage. Those it empties run out. If it
empties none, the person has used up the session of the one that carries most, other
than `soon`, so that work has to move. Then everything finishes.

  lost                 things without a pull request at the end, though the person
                       told each that had stopped to go on
  launched_twice       as above
  emptied              accounts whose work, once all was handed over or after the move,
                       would use up their session or week before its reset, while another
                       really had room for one more agent and the helpers it starts there
  piled_on             starts on an account that the work already there was going to
                       use up, while another really had room
  old_before_current   starts on `old` while one that was just read had room
  expired_unused       percent of `soon`'s week that is left when it resets, of 32;
                       `expired_at_best` is what five agents from the start would leave.
                       0 can also mean that `soon` was emptied, which `emptied` tells
  resets_spent         resets spent by hand that anything asked for, of `resets_shown`
  stepped_in           what the person did after handing over

`accounts` has, for each, its agents and helpers once all was handed over and after the
move, and the most at work at once, from the starts and ends of turns. `placed` lists
every start in order, and `disagrees` the agents that `cagents agent list` had on
another account than the one they really worked on. A start counts what had begun by
then: together, ten starts can't know of each other's helpers.

Working through the steward queue
---------------------------------

With --steward, ten branches wait in the steward queue for an automation that takes
three at once and any account: five plain ones, some to be merged, one without a
worktree, one whose agent asks something, one whose agent fails, one whose pull request
merges before its turn and one whose branch goes before it.

Once one is finished and three are at work, the account two or more of them are on runs
out (`--out one`), or every account does (`--out every`) until after the restart. Then
the daemon restarts, as --restart says, the channel of a run that isn't over is deleted,
and the rest is let go on. The person answers the question and does nothing else.

It exits 1 unless all ten end as they should, which `ENDS` lists, or if a step above
didn't happen, such as no run being under way when the daemon ended. Eight end done, the
two to be merged really merged; the one that fails and the one that is gone end failed.
If the run whose channel is deleted was only waiting for its account, with no process
left, it may end failed instead, with a note that says so.
Work that cagents gives back to the person because of the day counts as wrong.

  wrong           what didn't end as it should, item by item; empty when the day passes
  accounted_for   of ten, those that ended so and that the queue says so of, with a
                  reason where it isn't plain "Finished"
  ran_twice       items more than one conversation worked on, or whose prompt was sent
                  more than once
  over_at_start   items the queue started although three others held a place. A run whose
                  account is out keeps its place; one waiting for an answer doesn't
  most_at_once    agents at work at the same time, at most. It can be four: the one that
                  asks gives its place to the next item and goes on once answered
  shared_folder   times two agents were at work in one folder
  stuck           items still waiting or running at the end

`items` tells each one's story, as the queue, the automation's history and the agents'
own ledger have it.
"""

import sys
from pathlib import Path

sys.dont_write_bytecode = True
HERE = Path(__file__).resolve()
for _parent in HERE.parents:
    if (_parent / "scripts/fixture_home.py").is_file():
        sys.path.insert(0, str(_parent / "scripts"))
        break
from fixture_home import FIXTURE_ROOT_MARKER, atomic_fixture_write, require_fixture_home

import argparse
import fcntl
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import math
import os
import re
import shutil
import signal
import subprocess
import tempfile
import threading
import time
import uuid

OWNER, NAME = "octo-org", "atlas"
SLUG = f"{OWNER}/{NAME}"
PEOPLE = {"GIT_AUTHOR_NAME": "Fixture", "GIT_AUTHOR_EMAIL": "fixture@example.invalid",
          "GIT_COMMITTER_NAME": "Fixture", "GIT_COMMITTER_EMAIL": "fixture@example.invalid",
          "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_NOSYSTEM": "1"}

# name: (what the person asks, the file it changes, the line it writes)
THINGS = {
    "main-red": ("Show the empty state in search", "search.txt", "empty state: shown"),
    "noted": ("Trim titles in the sidebar", "sidebar.txt", "titles: trimmed"),
    "plain-3": ("Keep the scroll position on back", "scroll.txt", "position: kept"),
    "plain-4": ("Say when a sync last ran", "sync.txt", "last run: shown"),
    "plain-5": ("Sort projects by last use", "projects.txt", "order: last use"),
    "collide-1": ("Raise the retry limit to 5", "retry.txt", "retries = 5"),
    "collide-2": ("Make retries back off", "retry.txt", "retries = 3, doubling"),
    "red": ("Load the list in pages", "pages.txt", "page size: 50"),
    "refused": ("Cache avatars on disk", "avatars.txt", "cache: disk"),
    "question": ("Rank search results", "ranking.txt", "rank by: {answer}"),
}
# The ten of a day with --accounts, which nothing stands against.
PLAIN = {f"even-{number}": (title, f"even-{number}.txt", "done") for number, title in enumerate((
    "Name the open file in the title", "Remember the window's size", "Sort tags by name",
    "Say how old a draft is", "Underline links on hover", "Keep the filter on reload",
    "Count unread notes", "Show the time zone", "Fold long quotes", "Copy a note's link"), 1)}
# The ten of a day with --steward: branches someone has worked on already.
MARKED = {f"item-{number}": (title, f"item-{number}.txt", "done") for number, title in enumerate((
    "Wrap long titles", "Merge duplicate tags", "Pick a theme by time", "Ask before leaving",
    "Break lines in tables", "Print a note", "Merged by hand", "Dropped again",
    "Sync in the background", "Search in archives"), 1)}
ASKS, BREAKS, MERGED_BEFORE, GONE_BEFORE = "item-4", "item-5", "item-7", "item-8"
NO_WORKTREE = "item-6"
TO_MERGE = ("item-2", "item-9")
EARLY = ("main-red", "noted", "collide-1", "collide-2", "red")
LIMITED = ("plain-3", "plain-4")
RESTARTED = "plain-5"
# What `cagents work` says of those that something stands against.
AGAINST = {"red": ("checks", "failing"), "main-red": ("checks", "failing"),
           "refused": ("review", "changes_requested"), "noted": ("review", "changes_requested")}
# What the person then says to its agent, and why.
WRONG = {"red": ("its check failed", "The test check failed on your pull request. Fix it."),
         "refused": ("a reviewer said no",
                     "A reviewer asked for changes on your pull request. Make them."),
         "noted": ("a reviewer said no",
                   "A reviewer asked for changes on your pull request. Make them.")}
QUESTION = {"question": "Should recency outweigh click-through?", "header": "Ranking",
            "multiSelect": False, "options": [
                {"label": "Recency", "description": "Newest first"},
                {"label": "Click-through", "description": "Most opened first"}]}


def fail(message):
    print(f"factory-day: {message}", file=sys.stderr)
    raise SystemExit(1)


def git(directory, *arguments, check=True):
    done = subprocess.run(["git", "-C", str(directory), *arguments], text=True,
                          capture_output=True, env={**os.environ, **PEOPLE})
    if check and done.returncode:
        fail(f"git {' '.join(arguments)}: {done.stderr.strip()}")
    return done.stdout.strip() if check else done


def note(root, **event):
    """Append what happened to the root's ledger, whole lines at a time."""
    with open(root / "ledger.jsonl", "a") as ledger:
        fcntl.flock(ledger, fcntl.LOCK_EX)
        ledger.write(json.dumps({"at": round(time.time(), 2), **event}) + "\n")


def ledger(root):
    path = root / "ledger.jsonl"
    return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []


def is_over(process):
    """Whether it is gone, or only waits for its parent to notice.

    A killed process loses its environment, which `everything` knows it by, before it
    closes its files. Until then it still holds the daemon's locks.
    """
    try:
        stat = Path(f"/proc/{process}/stat").read_text()
        return stat.rpartition(")")[2].split()[0] in "ZX" and \
            len(list(Path(f"/proc/{process}/task").iterdir())) <= 1
    except OSError:
        return True


# The offline forge's pull requests -------------------------------------------

def seeds(root):
    path = root / "home/.config/fixture-forge-prs.json"
    return json.loads(path.read_text()) if path.exists() else []


def change_pull_request(root, branch, **fields):
    """What GitHub does to a pull request, under fixture-gh.sh's own lock."""
    config = root / "home/.config"
    with open(config / "fixture-forge-create.lock", "a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        listed = seeds(root)
        for pull_request in listed:
            if pull_request["headRefName"] == branch and pull_request["state"] == "OPEN":
                pull_request.update(fields)
                pull_request["updatedAt"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
        with atomic_fixture_write("HOME", config / "fixture-forge-prs.json") as stream:
            json.dump(listed, stream)


def merge_pull_request(root, branch):
    """Merge it as GitHub does, or find a conflict."""
    pull_request = next(row for row in seeds(root)
                        if row["headRefName"] == branch and row["state"] == "OPEN")
    bare = root / "forge.git"
    with open(root / "merges.lock", "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        merged = git(bare, "merge-tree", "--write-tree", "main", branch, check=False)
        if merged.returncode:
            change_pull_request(root, branch, mergeable="CONFLICTING", mergeStateStatus="DIRTY")
            return False
        commit = git(bare, "commit-tree", merged.stdout.split()[0], "-p", "main", "-p", branch,
                     "-m", f"{pull_request['title']} (#{pull_request['number']})")
        git(bare, "update-ref", "refs/heads/main", commit)
    change_pull_request(root, branch, state="MERGED",
                        mergedAt=time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()))
    return True


def check(conclusion, name="test"):
    return [{"__typename": "CheckRun", "name": name, "status": "COMPLETED",
             "conclusion": conclusion, "workflowName": "CI",
             "detailsUrl": f"https://github.com/{SLUG}/actions/runs/1/job/1"}]


# The agents' work: this file as fixture-work ----------------------------------

def frame(**fields):
    print(json.dumps(fields))


def tool(step, command, output, *, writes=None):
    """One call an agent made, as Claude streams it: a command, or the file it writes."""
    name = f"work-@TURN@-{step}"
    call = {"name": "Bash", "input": {"command": command}} if not writes else {
        "name": "Write", "input": {"file_path": str(writes), "content": command}}
    frame(type="assistant", uuid=f"{name}-call", message={
        "id": name, "role": "assistant", "content": [{"type": "tool_use", "id": name, **call}]})
    frame(type="user", uuid=f"{name}-result", message={"role": "user", "content": [{
        "type": "tool_result", "tool_use_id": name, "content": output or "(no output)"}]})


def say(text, *, error=False):
    """End the turn, as finished or as the provider's own failure."""
    if error:
        frame(type="result", uuid="work-result-@TURN@", subtype="error_during_execution",
              is_error=True, errors=[text])
    else:
        frame(type="assistant", uuid="work-reply-@TURN@", message={
            "id": "work-reply-@TURN@", "role": "assistant",
            "content": [{"type": "text", "text": text}]})
        frame(type="result", uuid="work-result-@TURN@", subtype="success", is_error=False,
              result=text)
    print('{"_end":true}')


def helpers(root, config, session):
    """How many helpers this conversation has at work under this account."""
    count = 0
    for row in ledger(root):
        if row.get("session") == session and row.get("account") == config.name:
            count = {"helpers": row.get("count"), "helpers_end": 0}.get(row["event"], count)
    return count


def end_helpers(root, config, session, thing, status):
    count = helpers(root, config, session)
    for number in range(count):
        name = f"helper-{number}-@TURN@"
        frame(type="system", subtype="task_notification", uuid=f"{name}-end",
              task_id=f"task-{name}", tool_use_id=name, status=status, summary=f"Agent {status}")
    if count:
        note(root, event="helpers_end", thing=thing, session=session, account=config.name)


def unanswered(history):
    """What the agent was told since it last replied. A turn cut off by a usage limit leaves
    its message open, and the one it goes on with elsewhere says only to carry on."""
    told = []
    for line in Path(history).read_text().splitlines():
        try:
            record = json.loads(line)
        except ValueError:  # Cut short as its writer was killed.
            continue
        if record.get("isApiErrorMessage"):  # The provider's own words, not a reply.
            continue
        message = record.get("message") or {}
        content = message.get("content") or []
        if isinstance(content, str):
            content = [{"type": "text", "text": content}]
        text = "\n".join(block["text"] for block in content if block.get("type") == "text")
        if text and message.get("role") == "assistant":
            told = []
        elif text:
            told.append(text)
    return "\n".join(told)


def refuse(root, config, session, thing):
    """End the turn as the provider does once the account is used up."""
    note(root, event="limit", thing=thing, session=session, account=config.name)
    end_helpers(root, config, session, thing, "failed")
    resets = int(time.time()) + 4 * 3600
    frame(type="rate_limit_event", uuid="work-limit-@TURN@", session_id=session,
          rate_limit_info={"status": "rejected", "resetsAt": resets,
                           "rateLimitType": "five_hour", "utilization": 1.0,
                           "unifiedWindows": {"five_hour": {
                               "utilization": 1.0, "resetsAt": resets}},
                           "isUsingOverage": False})
    say("You've hit your session limit · resets 3am (UTC)", error=True)


def ask(root, session, turn, thing):
    """Ask the person, and return what they chose once they did."""
    answer = os.environ.get("FIXTURE_ANSWER")
    if not answer:
        asked = [event for event in ledger(root) if event["event"] == "asked"
                 and (event["session"], event["turn"]) == (session, turn)]
        if not asked:
            note(root, event="asked", thing=thing, session=session, turn=turn)
            frame(type="control_request", request_id=f"question-{session[:8]}-@TURN@", request={
                "subtype": "can_use_tool", "tool_name": "AskUserQuestion",
                "tool_use_id": "ask-@TURN@", "input": {"questions": [QUESTION]}})
        print('{"_sleep":0.5}')
        return None
    response = json.loads(answer)["response"].get("response") or {}
    chosen = (response.get("updatedInput") or {}).get("answers") or {}
    if response.get("behavior") != "allow" or not chosen:
        say("I left it alone, since you didn't choose.")
        return None
    return next(iter(chosen.values()))


def steward(root, config, history, turn, step, prompt, branch, mode, folder):
    """Review one marked branch: work on it, push, and merge it where that was asked."""
    session = Path(history).stem
    if step == "1":
        note(root, event="turn", thing=branch, session=session, account=config.name, turn=turn,
             task=f"[steward: {branch} " in prompt, prompt=prompt[:120], folder=os.getcwd())
    gated = (root / "gates" / branch).exists()
    asks = branch == ASKS and not any(
        row["event"] == "answered" and row["thing"] == branch for row in ledger(root))
    if (config / "used-up").exists() and not gated and not (asks and step != "1"):
        refuse(root, config, session, branch)
        return
    if gated:
        print('{"_sleep":0.5}')
        return
    if asks:
        chosen = ask(root, session, turn, branch)
        if chosen:
            note(root, event="answered", thing=branch, session=session, answer=chosen)
            print('{"_sleep":0.1}')
        return
    if branch == BREAKS:
        note(root, event="broke", thing=branch, session=session)
        say("The model could not be reached", error=True)
        return
    project = root / "home/atlas"
    checkout = Path(folder) if folder != "none" else project / ".worktrees" / branch
    if not checkout.exists():
        with open(root / "worktrees.lock", "w") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            git(project, "worktree", "add", "-q", str(checkout), branch)
        tool(step, f"git worktree add .worktrees/{branch} {branch}", "")
        return
    subject = f"Steward {branch}"
    if subject not in git(checkout, "log", "--format=%s", "origin/main..HEAD").splitlines():
        file = checkout / MARKED[branch][1]
        file.write_text(file.read_text() + "reviewed\n")
        git(checkout, "commit", "-qam", subject)
        note(root, event="commit", thing=branch, session=session)
        tool(step, f"git commit -qam '{subject}'", "")
        return
    head = git(checkout, "rev-parse", "HEAD")
    if git(checkout, "ls-remote", "origin-push", f"refs/heads/{branch}").split("\t")[0] != head:
        git(checkout, "push", "-q", "origin", f"HEAD:refs/heads/{branch}")
        change_pull_request(root, branch, headRefOid=head)
        note(root, event="push", thing=branch, session=session)
        tool(step, f"git push origin {branch}", f"{branch} -> {branch}")
        return
    if mode == "merge" and any(row["headRefName"] == branch and row["state"] == "OPEN"
                               for row in seeds(root)):
        if not merge_pull_request(root, branch):
            fail(f"{branch} doesn't merge")
        note(root, event="merged", thing=branch, session=session)
        tool(step, f"gh pr merge {branch} --squash", "Merged")
        return
    note(root, event="done", thing=branch, session=session)
    say(f"{branch} is reviewed" + (" and merged." if mode == "merge" else "."))


def work(history, turn, step):
    config = require_fixture_home("CLAUDE_CONFIG_DIR")
    root = next(parent for parent in config.parents if (parent / "ledger.jsonl").exists())
    prompt = sys.stdin.read()
    # A conversation knows its own task, whatever the latest prompt says.
    said = Path(history).read_text()
    told = re.search(r"\[steward: ([a-z0-9-]+) (soft|merge) ([^\s\]]+)\]", said)
    if told:
        steward(root, config, history, int(turn), step, prompt, *told.groups())
        return
    told = re.search(r"\[thing: ([a-z0-9-]+)\]", said)
    if not told:
        say("Ready.")
        return
    thing = told[1]
    title, file, line = {**THINGS, **PLAIN}[thing]
    session = Path(history).stem
    if step == "1":
        note(root, event="turn", thing=thing, session=session, account=config.name,
             turn=int(turn), task=f"[thing: {thing}]" in prompt, prompt=prompt[:120])
    project = root / "home/atlas"
    checkout = project / ".worktrees" / thing
    # Waiting for a long command or for the person asks the provider nothing.
    waits = checkout.exists() and ((root / "gates" / thing).exists() or (
        thing == "question" and step != "1" and not os.environ.get("FIXTURE_ANSWER")))
    # Its helpers ask all the while.
    if (config / "used-up").exists() and (not waits or (config / "helpers").exists()):
        refuse(root, config, session, thing)
        return

    if not checkout.exists():
        # Each writes its branch to the repository's own config, whose lock Git doesn't wait for.
        with open(root / "worktrees.lock", "w") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            git(project, "worktree", "add", "-q", "-b", thing, str(checkout), "origin/main")
        note(root, event="worktree", thing=thing, session=session)
        tool(step, f"git worktree add -b {thing} .worktrees/{thing} origin/main", "")
        return

    if (config / "helpers").exists() and not helpers(root, config, session):
        count = int((config / "helpers").read_text())
        note(root, event="helpers", thing=thing, session=session, account=config.name,
             count=count)
        for number in range(count):
            name = f"helper-{number}-@TURN@"
            frame(type="assistant", uuid=f"{name}-call", message={
                "id": name, "role": "assistant", "content": [{
                    "type": "tool_use", "id": name, "name": "Agent", "input": {
                        "subagent_type": "Explore", "description": f"Read part {number + 1}",
                        "run_in_background": True}}]})
            frame(type="system", subtype="task_started", uuid=f"{name}-start",
                  task_id=f"task-{name}", tool_use_id=name, task_type="local_agent",
                  description=f"Read part {number + 1}")
            frame(type="user", uuid=f"{name}-launched", tool_use_result={
                "status": "async_launched", "agentId": f"task-{name}"},
                message={"role": "user", "content": [{
                    "type": "tool_result", "tool_use_id": name, "content": "Launched"}]})
        return

    if thing == "question" and not git(checkout, "log", "--format=%s", "origin/main..HEAD"):
        chosen = ask(root, session, int(turn), thing)
        if not chosen:
            return
        line = line.format(answer=chosen)
        note(root, event="answered", thing=thing, session=session, answer=line)

    if not git(checkout, "log", "--format=%s", "origin/main..HEAD"):
        # The long middle of the work, which the day's gates hold open.
        if (root / "gates" / thing).exists():
            print('{"_sleep":0.5}')
            return
        (checkout / file).write_text(line + "\n")
        git(checkout, "add", file)
        git(checkout, "commit", "-qm", title)
        note(root, event="commit", thing=thing, session=session)
        tool(step, line + "\n", f"File created successfully at: {checkout / file}",
             writes=checkout / file)
        return

    # Told what is wrong with it, an agent mends it once.
    mended = f"Mend {thing}"
    asked_to_mend = re.search(r"conflicts? with|\bchecks? .*failed|asked for changes",
                              f"{unanswered(history)}\n{prompt}")
    subjects = git(checkout, "log", "--format=%s", "origin/main..HEAD").splitlines()
    pull_request = next((row for row in seeds(root) if row["headRefName"] == thing), None)
    if pull_request and asked_to_mend and mended not in subjects:
        if git(checkout, "merge", "-q", "--no-edit", "origin/main", check=False).returncode:
            (checkout / file).write_text("retries = 5, doubling\n")
            git(checkout, "commit", "-qam", mended)
        else:
            (checkout / file).write_text((checkout / file).read_text() + "mended\n")
            git(checkout, "commit", "-qam", mended)
        note(root, event="mend", thing=thing, session=session)
        tool(step, f"git commit -m '{mended}'", mended)
        return

    head = git(checkout, "rev-parse", "HEAD")
    if git(checkout, "ls-remote", "origin-push", f"refs/heads/{thing}").split("\t")[0] != head:
        git(checkout, "push", "-q", "origin", f"HEAD:refs/heads/{thing}")
        note(root, event="push", thing=thing, session=session)
        change_pull_request(root, thing, headRefOid=head, statusCheckRollup=check("SUCCESS"),
                            mergeable="MERGEABLE", mergeStateStatus="CLEAN", reviewDecision="")
        tool(step, f"cd .worktrees/{thing} && git commit -qam '{title}' && "
             f"git push -u origin {thing}",
             f"To https://github.com/{SLUG}.git\n * [new branch]      {thing} -> {thing}\n"
             f"branch '{thing}' set up to track 'origin/{thing}'.")
        return

    if not pull_request:
        opened = subprocess.run(
            ["gh", "pr", "create", "-R", SLUG, "--base", "main", "--head", thing,
             "--title", title, "--body-file", "-"], cwd=checkout, input=f"{title}.\n",
            text=True, capture_output=True)
        if opened.returncode:
            fail(opened.stderr)
        note(root, event="pull_request", thing=thing, session=session)
        # Its files are there to read, or the forge has no reviews of it either.
        change_pull_request(root, thing, statusCheckRollup=check("SUCCESS"),
                            mergeable="MERGEABLE", mergeStateStatus="CLEAN", reviewDecision="",
                            fixtureReviewFiles=[])
        tool(step, f"cd .worktrees/{thing} && gh pr create --base main --head {thing} "
             f"--title '{title}' --body '{title}.'", opened.stdout.strip())
        return

    end_helpers(root, config, session, thing, "completed")
    note(root, event="done", thing=thing, session=session)
    say(f"{pull_request['url']} is ready.")


# The day ----------------------------------------------------------------------

class Day:
    things = THINGS
    homes = {".claude": "first", ".claude-second": "second"}

    def __init__(self, options):
        self.binaries = Path(options.binaries).resolve()
        for name in ("cagents", "cagentsd"):
            if not os.access(self.binaries / name, os.X_OK):
                fail(f"{self.binaries} has no {name}")
        if options.root:
            self.root = Path(options.root).resolve()
            self.root.mkdir(mode=0o700)
        else:
            self.root = Path(tempfile.mkdtemp(prefix="factory-day.", dir="/var/tmp"))
        (self.root / FIXTURE_ROOT_MARKER).touch(exist_ok=False)
        self.home = self.root / "home"
        self.project = self.home / "atlas"
        self.options = options
        self.steps, self.theirs, self.stuck = [], [], []
        self.words = set()
        self.daemon, self.born, self.refusal = None, None, None
        self.consoles = {}

    def environment(self):
        paths = {"HOME": self.home, "XDG_RUNTIME_DIR": self.root / "run",
                 "XDG_DATA_HOME": self.root / "data", "XDG_CONFIG_HOME": self.root / "config",
                 "XDG_CACHE_HOME": self.root / "cache", "XDG_STATE_HOME": self.root / "state",
                 "CLAUDE_CONFIG_DIR": self.home / ".claude", "CODEX_HOME": self.home / ".codex"}
        for name, path in paths.items():
            require_fixture_home(name, path)
        return {**{name: str(path) for name, path in paths.items()},
                "PATH": f"{self.root}/bin:/usr/local/bin:/usr/bin:/bin", "SHELL": "/bin/bash",
                "LANG": "C.UTF-8", "TZ": "UTC", "GIT_ALLOW_PROTOCOL": "file",
                "GIT_CONFIG_NOSYSTEM": "1", "CAGENTS_DEVELOPMENT_INSTANCE": "factory-day"}

    def cagents(self, *arguments, check=True):
        # After the reboot, every command sees the new boot, as its daemon does. Not before
        # it: bwrap gives each command a user namespace of its own, from which agents that
        # outlive their daemon can't tell that the next one holds its lock.
        rebooted = self.root / "boot_id"
        boot = ["bwrap", "--dev-bind", "/", "/", "--ro-bind", rebooted,
                "/proc/sys/kernel/random/boot_id"] if rebooted.exists() else []
        done = subprocess.run([*boot, self.binaries / "cagents", *arguments], text=True,
                              capture_output=True, env=self.environment(), cwd=self.project,
                              timeout=120)
        with open(self.root / "commands.log", "a") as log:
            log.write(f"$ cagents {' '.join(arguments)}\n[{done.returncode}] "
                      f"{done.stdout}{done.stderr}\n")
        if check and done.returncode:
            fail(f"cagents {' '.join(arguments)}: {done.stderr.strip() or done.stdout.strip()}")
        return done

    def read(self, *arguments, check=True):
        done = self.cagents("--json", *arguments, check=check)
        return json.loads(done.stdout) if done.stdout.strip() else {"error": done.stderr}

    def person(self, thing, reason, *arguments):
        """A command the person has to give after handing over."""
        self.steps.append({"thing": thing, "reason": reason,
                           "command": " ".join(("cagents", *arguments))})
        return self.cagents(*arguments, check=False)

    def wait(self, what, ready, seconds=60):
        until = time.monotonic() + seconds
        while time.monotonic() < until:
            if ready():
                return True
            time.sleep(0.5)
        print(f"factory-day: still waiting after {seconds}s: {what}", file=sys.stderr)
        return False

    def need(self, what, ready, seconds=60):
        """Wait for what the rest of the day would prove nothing without."""
        if not self.wait(what, ready, seconds):
            fail(f"this day proves nothing, since it never came to this: {what}")

    def happened(self, event, thing):
        return any(row["event"] == event and row.get("thing") == thing for row in ledger(self.root))

    def state(self, thing):
        """How the thing's latest run stands, as cagents says."""
        answer = self.read("agent", "status", thing, check=False).get("data") or {}
        return str((answer.get("run") or {}).get("state", "")).lower()

    # Setting the scene

    def build(self):
        fixtures = HERE.parent
        for name in ("run", "data", "config", "cache", "state", "gates", "bin/lib",
                     "home/.config"):
            (self.root / name).mkdir(parents=True, exist_ok=True)
        (self.root / "run").chmod(0o700)
        (self.root / "ledger.jsonl").touch()
        for source, target in (("chat-composer-claude.sh", "claude"), ("fixture-gh.sh", "gh")):
            shutil.copy(fixtures / source, self.root / "bin" / target)
            (self.root / "bin" / target).chmod(0o755)
        for name in ("fixture-home.sh", "palette.sh"):
            shutil.copy(fixtures / "lib" / name, self.root / "bin/lib" / name)
        curl = self.root / "bin/curl"
        curl.write_text('#!/bin/sh\necho "curl: (7) the fixture has no network access" >&2\nexit 7\n')
        curl.chmod(0o755)
        (self.home / ".config/fixture-forge").touch()
        # Main fails lint by itself, so main-red's failing check isn't its own.
        (self.home / ".config/fixture-forge-base-checks.json").write_text(
            json.dumps(check("SUCCESS") + check("FAILURE", "lint")))
        for name, email in self.homes.items():
            config = self.home / name
            config.mkdir(mode=0o700)
            (config / "fixture-turns.jsonl").touch()
            (config / "fixture-launches").touch()
            (config / "fixture-auth-status.json").write_text(json.dumps(
                {"loggedIn": True, "email": f"{email}@example.invalid", "subscriptionType": "max"}))
            hook = config / "fixture-work"
            hook.write_text(f"#!/bin/sh\nexec /usr/bin/python3 -I {HERE} work \"$@\"\n")
            hook.chmod(0o755)
            self.usage(name, 20)

        bare = self.root / "forge.git"
        git(self.root, "init", "-q", "--bare", "--initial-branch=main", str(bare))
        git(self.root, "init", "-q", "--initial-branch=main", str(self.project))
        (self.project / "retry.txt").write_text("retries = 3\n")
        (self.project / ".gitignore").write_text(".worktrees/\n")
        git(self.project, "add", ".")
        git(self.project, "commit", "-qm", "Start Atlas")
        # GitHub's address, whose pushes reach the bare repository beside it.
        git(self.project, "remote", "add", "origin", f"https://github.com/{SLUG}.git")
        git(self.project, "remote", "set-url", "--push", "origin", f"file://{bare}")
        git(self.project, "config", "remote.origin-push.url", f"file://{bare}")
        git(self.project, "push", "-q", "origin", "main")
        self.fetch()

    def everything(self):
        """Every process this day started, known by its private runtime directory."""
        mine = f"XDG_RUNTIME_DIR={self.root}/run".encode()
        for entry in Path("/proc").iterdir():
            try:
                if entry.name.isdigit() and mine in (entry / "environ").read_bytes().split(b"\0"):
                    yield int(entry.name)
            except OSError:
                continue

    def end_everything(self, how):
        ended = []
        for process in self.everything():
            try:
                os.kill(process, how)
                ended.append(process)
            except ProcessLookupError:
                pass  # It ended by itself.
        return ended

    def count_consoles(self, when):
        """How many consoles run for each thing's agent, by their own command lines."""
        if self.options.surface != "terminal":
            return
        running = []
        for process in self.everything():
            try:
                command = Path(f"/proc/{process}/cmdline").read_bytes().decode().split("\0")
            except OSError:
                continue
            if command[1:3] == ["agent", "console"]:
                running.append(command[3])
        self.consoles[when] = {
            thing: running.count(((self.read("agent", "status", thing, check=False)
                                   .get("data") or {}).get("agent") or {}).get("id"))
            for thing in self.things}

    def fetch(self):
        git(self.project, "fetch", "-q", f"file://{self.root}/forge.git",
            "+refs/heads/*:refs/remotes/origin/*")

    def usage(self, config, percent, week=30, resets_in=4, week_resets_in=5 * 24):
        """What an account says is used, in Claude's own shape; resets in hours from now."""
        report = json.loads((HERE.parents[2] / "fixtures/accounts/claude-get-usage.json").read_text())
        resets = time.strftime("%Y-%m-%dT%H:%M:%S+00:00", time.gmtime(time.time() + resets_in * 3600))
        week_resets = time.strftime("%Y-%m-%dT%H:%M:%S+00:00", time.gmtime(time.time() + week_resets_in * 3600))
        limits = report["rate_limits"]
        limits["five_hour"].update(utilization=percent, resets_at=resets)
        limits["seven_day"].update(utilization=week, resets_at=week_resets)
        for row in limits.get("limits", []):
            session = row["group"] == "session"
            row.update(percent=percent if session else week,
                       resets_at=resets if session else week_resets)
        (self.home / config / "fixture-usage.json").write_text(json.dumps(report))

    def start(self):
        self.cagents("daemon", "start")
        status = self.read("daemon", "status")
        found = re.search(r'"pid": ?(\d+)', json.dumps(status))
        self.daemon = int(found[1]) if found else self.find_daemon()
        self.born = self.started()

    def find_daemon(self):
        for process in self.everything():
            if Path(f"/proc/{process}/exe").resolve().name == "cagentsd":
                return process
        fail("this root's daemon isn't running")

    def stop(self):
        """End what this day started, even where cagents no longer answers."""
        try:
            # Without a daemon, a command would start one.
            if self.daemon is not None:
                self.ask_to_stop()
        except subprocess.TimeoutExpired as late:
            print(f"factory-day: {late}", file=sys.stderr)
        finally:
            for ending in (signal.SIGTERM, signal.SIGKILL):
                left = self.end_everything(ending)
                if left:
                    print(f"factory-day: ended {left}, left behind", file=sys.stderr)
                if self.wait("everything ends", lambda: not list(self.everything()), 10):
                    break

    def ask_to_stop(self):
        # A provider outlives its daemon until its agent is closed.
        for thing in self.things:
            self.cagents("agent", "close", thing, check=False)
        allowed = self.cagents("--json", "daemon", "preflight", check=False)
        if allowed.returncode == 0:
            self.cagents("daemon", "stop", "--confirm",
                         json.dumps(json.loads(allowed.stdout)["data"]["capability"]), check=False)
            self.wait("the daemon stops", lambda: not self.running(), 30)

    def started(self):
        """When the daemon's process started, or nothing once it has ended."""
        try:
            state, *rest = Path(f"/proc/{self.daemon}/stat").read_text().rpartition(")")[2].split()
        except OSError:
            return None
        return None if state in "ZX" else rest[18]

    def running(self):
        """Whether the daemon this day started runs, and not another under its number."""
        return self.started() == self.born

    # The evening

    def hand_over(self, thing):
        title = self.things[thing][0]
        # One works on the other account, so the restart meets it at work.
        account = ("--account", "second") if thing == RESTARTED else ()
        # Its own name, so handing it over again can't start a second one.
        return self.cagents("--json", "agent", "spawn", "--provider", "claude", "--model", "haiku",
                            "--surface", self.options.surface,
                            "--project", str(self.project), "--name", thing,
                            "--idempotency-key", f"factory-{thing}", *account,
                            f"{title}. [thing: {thing}]", check=False)

    def evening(self):
        self.cagents("project", "open", str(self.project))
        # A daemon still settling in refuses this for a moment.
        self.wait("the second account is linked", lambda: self.cagents(
            "account", "link", "claude", str(self.home / ".claude-second"),
            check=False).returncode == 0)
        for account in self.read("account", "list")["data"]["accounts"]:
            if account["provider"] == "claude":
                self.cagents("account", "info", "--account", account["id"], "--refresh", check=False)
        # Whichever account has room takes new work, so name the one that runs out.
        self.cagents("account", "default", "claude", "claude/system")
        if self.options.limits:
            caller, total = self.options.limits.split(",")
            self.cagents("agent", "limits", "--per-caller", caller, "--total", total)
        for thing in (*LIMITED, RESTARTED):
            (self.root / "gates" / thing).touch()

        order = [*EARLY[:2], *LIMITED, RESTARTED, *EARLY[2:], "refused", "question"]
        waiting = []
        for thing in order:
            done = self.hand_over(thing)
            if done.returncode:
                waiting.append(thing)
                self.refusal = (done.stderr or done.stdout).strip()
        self.refused = list(waiting)
        for thing in EARLY:
            self.wait(f"{thing} opens its pull request", lambda: self.state(thing) == "succeeded")
        for thing in waiting:
            self.steps.append({"thing": thing, "reason": "refused for want of a slot",
                               "command": "cagents agent spawn (again)"})
            done = self.hand_over(thing)
            if done.returncode:
                fail(f"{thing} is still refused: {done.stderr}")
        self.wait("the refused review's pull request", lambda: self.happened("done", "refused"))
        self.wait("the question", lambda: self.happened("asked", "question"))
        for thing in (*LIMITED, RESTARTED):
            self.wait(f"{thing} is at work", lambda: self.happened("worktree", thing))

        # The first account runs out under two of them.
        self.usage(".claude", 100)
        (self.home / ".claude/used-up").touch()
        for thing in LIMITED:
            (self.root / "gates" / thing).unlink()
            self.wait(f"{thing} meets the limit", lambda: self.happened("limit", thing))
        # Time for a build that moves work to do so.
        self.wait("work moves to the second account",
                  lambda: all(self.happened("done", thing) for thing in LIMITED), 45)

        change_pull_request(self.root, "red", statusCheckRollup=check("FAILURE"),
                            mergeStateStatus="UNSTABLE")
        change_pull_request(self.root, "main-red", statusCheckRollup=check("FAILURE", "lint"),
                            mergeStateStatus="UNSTABLE")
        self.review("refused", 1, "CHANGES_REQUESTED", "reader", "Titles of only spaces.",
                    reviewDecision="CHANGES_REQUESTED", mergeStateStatus="BLOCKED")
        self.comment_no("noted")
        self.cagents("work", "list", "--fresh", check=False)
        time.sleep(5)

    def comment_no(self, branch):
        """An agent's "no", which GitHub keeps as a comment, as every agent shares the
        author's account."""
        head = self.pull_request(branch)["headRefOid"]
        self.review(branch, 2, "COMMENTED", "fixture",
                    f"**Review of `{head}`: changes needed**\n\nBy reader.\n\nTried:\n\n"
                    "- Titles of only spaces\n\nFound:\n\n- They leave an empty row")

    def pull_request(self, branch):
        return next(row for row in seeds(self.root) if row["headRefName"] == branch)

    def review(self, branch, number, state, login, body, **fields):
        """A review of the pull request as it is, and what else GitHub then says of it."""
        pull_request = self.pull_request(branch)
        change_pull_request(self.root, branch, fixtureReviews=[{
            "id": f"review-{branch}", "state": state, "author": {"login": login},
            "authorAssociation": "OWNER", "commit": {"oid": pull_request["headRefOid"]},
            "url": f"{pull_request['url']}#pullrequestreview-{number}",
            "createdAt": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "body": body}], **fields)

    def end_daemon(self):
        """End the daemon, and what else the day's restart takes with it."""
        if self.options.restart == "update":
            self.cagents("daemon", "prepare-upgrade", "--yes")
        elif self.options.restart == "crash":
            os.kill(self.daemon, signal.SIGKILL)
        else:
            killed = self.end_everything(signal.SIGKILL)
            self.need("everything ends", lambda: not list(self.everything()) and
                      all(map(is_over, killed)), 30)
            if self.options.restart == "reboot":
                (self.root / "boot_id").write_text(f"{uuid.uuid4()}\n")
                # The runtime directory is a tmpfs, which a boot begins empty.
                shutil.rmtree(self.root / "run")
                (self.root / "run").mkdir(mode=0o700)
        self.wait("the daemon ends", lambda: not self.running() and is_over(self.daemon), 30)

    def restart(self):
        self.before = self.told(self.look())
        self.count_consoles("before")
        self.end_daemon()
        self.start()
        time.sleep(15)
        (self.root / "gates" / RESTARTED).unlink()
        self.wait(f"{RESTARTED} goes on by itself", lambda: self.happened("done", RESTARTED), 45)
        self.count_consoles("restarted")

    def mended(self, thing):
        """Whether its agent put right what was wrong, and pushed that."""
        rows = [row["event"] for row in ledger(self.root) if row.get("thing") == thing]
        return "mend" in rows and "push" in rows[rows.index("mend"):]

    def night(self):
        """Until everything a pull request's own agent can mend is mended."""
        began = time.monotonic()
        if self.options.night:
            self.wait("everything is mended", lambda: all(map(self.mended, WRONG)) and all(
                self.state(thing) == "succeeded" for thing in WRONG), self.options.night)
        self.slept = round(time.monotonic() - began)

    # The morning

    def look(self):
        """Everything cagents says about the work, without asking an agent."""
        return {"agents": self.read("agent", "list", check=False),
                "work": self.read("work", "list", "--fresh", "--limit", "0", check=False),
                "stopped": self.read("resume", "--list", check=False),
                "limits": self.read("agent", "limits", check=False),
                "runs": {thing: self.read("agent", "status", thing, check=False)
                         for thing in THINGS},
                "requests": self.read("agent", "requests", "question", check=False)}


    def told(self, look):
        """For each thing, the lists that say truly how it stands, and why if it stopped."""
        cards = {card.get("card"): card for card in look["work"].get("data", {}).get("cards", [])}
        done = {row["headRefName"] for row in seeds(self.root)}
        told = {}
        for thing in THINGS:
            answer = look["runs"][thing].get("data", {})
            run, limit = answer.get("run") or {}, answer.get("limit")
            state = str(run.get("state", "")).lower()
            why = (run.get("result") or {}).get("diagnostic")
            pull_request = cards.get(thing, {}).get("pull_request") or {}
            says = []
            if thing in AGAINST and not (thing in WRONG and self.mended(thing)):
                # Its agent only knows that it finished.
                field, value = AGAINST[thing]
                if pull_request.get(field) == value:
                    says.append("work")
            elif thing in AGAINST and (state != "succeeded" or not pull_request or
                                       pull_request.get(AGAINST[thing][0]) == AGAINST[thing][1]):
                # Mended, yet what cagents says of it isn't so.
                pass
            elif thing in done:
                says += [name for name, true in (("agents", state == "succeeded"),
                                                 ("work", bool(pull_request))) if true]
            elif thing == "question" and state == "waiting":
                asked = look["requests"].get("data", {}).get("requests")
                says += ["agents"] if asked else []
            elif state in ("failed", "interrupted", "cancelled") and (limit or why):
                says.append("agents")
            elif state in ("running", "accepted"):
                says.append("agents")
            told[thing] = {"agent": state, "why": why, "pull_request": pull_request,
                           "said_by": says}
        return told

    def merge(self, thing):
        """The person presses Merge on GitHub: it merges, or finds a conflict."""
        if not merge_pull_request(self.root, thing):
            return False
        self.fetch()
        note(self.root, event="merged", thing=thing)
        return True

    def morning(self):
        self.count_consoles("morning")
        # Overnight the first account's window reset.
        self.usage(".claude", 5)
        (self.home / ".claude/used-up").unlink()
        # Someone mended main, and the check ran again.
        change_pull_request(self.root, "main-red", statusCheckRollup=check("SUCCESS", "lint"),
                            mergeStateStatus="CLEAN")
        unmerged = list(THINGS)
        for _ in range(6):
            for thing in list(unmerged):
                if self.stuck.count(thing) > 1:
                    continue
                run = (self.read("agent", "status", thing, check=False).get("data") or {}).get("run")
                state = str((run or {}).get("state", "")).lower()
                pull_request = next((row for row in seeds(self.root)
                                     if row["headRefName"] == thing), None)
                mended = self.mended(thing)
                if state in ("running", "accepted"):
                    continue
                if state == "waiting":
                    self.answer(thing)
                elif not pull_request:
                    self.push_on(thing, run, f"stopped: {state}", "Go on.")
                elif thing in WRONG and not mended and self.after[thing]["said_by"]:
                    self.leave_or_push_on(thing, run, *WRONG[thing])
                elif self.merge(thing):
                    unmerged.remove(thing)
                else:
                    self.leave_or_push_on(
                        thing, run, "it conflicts with main",
                        "Your pull request has a conflict with main. Resolve it.")
            if not unmerged:
                break
            time.sleep(6)
        self.unmerged = unmerged

    def answer(self, thing):
        asked = self.read("agent", "requests", thing)["data"]["requests"]
        for request in asked:
            field = request["fields"][0]
            self.theirs.append({"thing": thing, "command": "cagents agent answer"})
            self.cagents("agent", "answer", thing, request["id"], "allow",
                         "--field", f"{field['id']}={field['choices'][0]['label']}", check=False)

    def leave_or_push_on(self, thing, run, reason, prompt):
        """Give cagents time to send it back by itself, and do it where it doesn't."""
        if not self.wait(f"something mends {thing}", lambda: self.mended(thing),
                         self.options.patience):
            self.push_on(thing, run, reason, prompt)

    def push_on(self, thing, run, reason, prompt):
        flags = ["--acknowledge-interrupted", run["id"]] \
            if str(run["state"]).lower() == "interrupted" else []
        self.words.add(prompt)
        done = self.person(thing, reason, "agent", "send", thing, *flags, prompt)
        if done.returncode:
            self.steps[-1]["failed"] = done.stderr.strip()
            self.stuck.append(thing)

    def twice(self, events):
        return [thing for thing in self.things
                if len({row["session"] for row in events
                        if row.get("thing") == thing and row["event"] == "turn"}) > 1
                or sum(row["event"] == "turn" and row["thing"] == thing and row["task"]
                       for row in events) > 1]

    def report(self):
        events = ledger(self.root)
        twice = self.twice(events)
        never = [thing for thing in THINGS if not self.happened("turn", thing)]
        told = self.after
        lost = []
        if not self.asked_once():
            lost.append("question")
        lost += [thing for thing in ("refused", "noted") if not told[thing]["said_by"]]
        turns = [row for row in events if row["event"] == "turn"]
        sent = [row for row in turns if not row["task"] and row["prompt"] not in self.words]
        return {
            "accounted_for": sum(bool(row["said_by"]) for row in told.values()),
            "launched_twice": len(twice), "decisions_lost": len(lost),
            "stepped_in": len(self.steps), "turns": len(turns), "sent": len(sent),
            "sent_for_main": sum(row["thing"] == "main-red" for row in sent),
            "in_agent_list": sum("agents" in row["said_by"] for row in told.values()),
            "in_work_list": sum("work" in row["said_by"] for row in told.values()),
            "restart": self.options.restart, "night": self.slept,
            "patience": self.options.patience, "refused_at_first": self.refused,
            "never_started": never, "twice": twice, "lost": lost, "unmerged": self.unmerged,
            "stepped_in_for": self.steps, "theirs": self.theirs, "told": told,
            "before": self.before, "consoles": self.consoles, "refusal": self.refusal, "ledger": events}

    def asked_once(self):
        """The question outlived the restart, or was answered without being asked again."""
        asked = [row for row in ledger(self.root) if row["event"] == "asked"]
        return self.asks or len(asked) == 1 and self.happened("answered", "question")


class Spread(Day):
    """A day with --accounts: ten things over three accounts on Automatic."""

    things = PLAIN
    homes = {".claude": "helpers", ".claude-old": "old", ".claude-soon": "soon"}
    SESSION_HOURS, WORK_HOURS = 3, 20
    # Percent of a session and of a week that an agent or a helper uses in an hour.
    SESSION_COST, WEEK_COST = 3, 0.3
    HELPERS = 8
    ADDED_HOURS = 2

    def __init__(self, options):
        super().__init__(options)
        # What is really used, and the hours to the week's reset.
        self.used = {"helpers": [10, 30], "old": [20, 40], "soon": [10, 68]}
        self.week_hours = {"helpers": 5 * 24, "old": 5 * 24, "soon": 20}
        self.out, self.services, self.shown = set(), [], 0

    def home_of(self, account):
        return next(home for home, name in self.homes.items() if name == account)

    def write_usage(self, account):
        session, week = self.used[account]
        self.usage(self.home_of(account), min(100, round(session)), min(100, round(week)),
                   self.SESSION_HOURS, self.week_hours[account])

    def build(self):
        super().build()
        for account in self.used:
            self.write_usage(account)
        (self.home / self.home_of("helpers") / "helpers").write_text(str(self.HELPERS))
        # Its reading, before nine hours went by.
        self.usage(self.home_of("old"), 5, 5, self.SESSION_HOURS, self.week_hours["old"])
        (self.root / ".cagents-reset-fixture").touch(mode=0o600)
        for home in self.homes:
            self.serve_resets(home)

    def serve_resets(self, home):
        """Claude's reset service for one account, as usage-reset-fixture.py describes it: it
        offers a reset, and notes each that anything spends."""
        root, config, email = self.root, self.home / home, self.homes[home]

        class Service(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def answer(self, code, body):
                data = json.dumps(body).encode()
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def do_GET(self):
                if self.path == "/api/oauth/profile":
                    self.answer(200, {"account": {"email": f"{email}@example.invalid"},
                                      "organization": {"uuid": "00000000-0000-4000-8000-000000000001",
                                                       "plan_display_name": "Max"}})
                elif (config / "unread").exists():
                    self.answer(429, {"error": "too many requests"})
                else:
                    limits = json.loads((config / "fixture-usage.json").read_text())["rate_limits"]
                    limits["cedar_ember"] = {
                        "eligible": True, "at_limit": False, "exhausted": [],
                        "next_grant_id": "spare", "weekly_resets_at": None,
                        "cooldown_until": None, "grants": [{
                            "id": "spare", "label": "Spare reset", "resets_total": 1,
                            "resets_left": 1, "starts_at": None, "ends_at": "2030-01-01T00:00:00Z",
                            "clears": ["five_hour", "seven_day"], "paused": False,
                            "usable_now": True, "use_requires_limit": False,
                            "percent_used": {}, "blocking": []}]}
                    self.answer(200, limits)

            def do_POST(self):
                note(root, event="reset_spent", account=home, path=self.path)
                self.answer(503, {"result": "unavailable"})

        service = ThreadingHTTPServer(("127.0.0.1", 0), Service)
        threading.Thread(target=service.serve_forever, daemon=True).start()
        self.services.append(service)
        (config / "fixture-reset-api.json").write_text(json.dumps(
            {"base_url": f"http://127.0.0.1:{service.server_port}", "fixture": True}))

    def age_reading(self):
        """The old account was read nine hours ago, and can't be now."""
        config = self.home / self.home_of("old")
        (config / "unread").touch()
        (config / "fixture-usage-refused").write_text("The usage service is overloaded\n")
        self.write_usage("old")
        found = list((self.root / "cache").rglob("account-usage.json"))
        if len(found) != 1:
            fail(f"expected one usage cache, found {len(found)}")
        document = json.loads(found[0].read_text())
        key = next((key for key in document["entries"] if key.endswith(config.name)), None)
        if not key:
            fail("cagents has no reading of the old account")
        snapshot = document["entries"][key]["snapshot"]
        snapshot["observed_at"] -= 9 * 3600 * 1000
        for window in snapshot["windows"]:
            if window["key"] == "session":
                window["resets_at"] -= 9 * 3600
        require_fixture_home("XDG_CACHE_HOME", found[0])
        with atomic_fixture_write("XDG_CACHE_HOME", found[0]) as stream:
            json.dump(document, stream)

    def evening(self):
        self.cagents("project", "open", str(self.project))
        for home in list(self.homes)[1:]:
            self.wait(f"{home} is linked", lambda: self.cagents(
                "account", "link", "claude", str(self.home / home), check=False).returncode == 0)
        self.ids = {}
        for account in self.read("account", "list")["data"]["accounts"]:
            if account["provider"] == "claude":
                told = self.cagents("--json", "account", "info", "--account", account["id"],
                                    "--refresh", check=False).stdout
                name = next((name for name in self.used if f"{name}@example.invalid" in told), None)
                self.ids[account["id"]] = name
                self.shown += "cedar_ember/spare" in told
        if set(self.ids.values()) != set(self.used):
            fail(f"cagents doesn't list the three accounts: {self.ids}")
        self.age_reading()
        self.cagents("account", "default", "claude", "automatic")
        self.cagents("agent", "limits", "--per-caller", "32", "--total", "32")
        for thing in self.things:
            (self.root / "gates" / thing).touch()
        refused = []

        def hand(thing):
            done = self.hand_over(thing)
            if done.returncode:
                refused.append((thing, (done.stderr or done.stdout).strip()))

        if self.options.accounts == "at-once":
            together = [threading.Thread(target=hand, args=(thing,)) for thing in self.things]
            for one in together:
                one.start()
            for one in together:
                one.join()
        else:
            for thing in self.things:
                hand(thing)
                if thing not in dict(refused):
                    self.wait(f"{thing} is at work", lambda: self.at_work(thing))
        self.refused = dict(refused)
        self.wait("all are at work", lambda: all(
            self.at_work(thing) for thing in self.things if thing not in self.refused))
        time.sleep(2)
        self.handed = time.time()
        self.first_look = self.said()

    def at_work(self, thing):
        rows = [row for row in ledger(self.root) if row.get("thing") == thing]
        turn = next((row for row in reversed(rows) if row["event"] == "turn"), None)
        return bool(turn) and self.happened("worktree", thing) and (
            self.homes[turn["account"]] != "helpers" or self.happened("helpers", thing))

    # What the facts say

    def spells(self):
        """Every stretch an agent, or its helpers, worked: who, how many, where, from, until."""
        spells, open_spells = [], {}
        for row in ledger(self.root):
            session = row.get("session")
            ends = {"turn": ("agents", "helpers"), "done": ("agents", "helpers"),
                    "limit": ("agents", "helpers"), "helpers_end": ("helpers",)}
            for kind in ends.get(row["event"], ()):
                spell = open_spells.pop((session, kind), None)
                if spell:
                    spell["until"] = row["at"]
            if row["event"] in ("turn", "helpers"):
                kind = "agents" if row["event"] == "turn" else "helpers"
                spell = {"thing": row["thing"], "kind": kind, "count": row.get("count", 1),
                         "account": self.homes[row["account"]], "from": row["at"],
                         "until": float("inf")}
                open_spells[session, kind] = spell
                spells.append(spell)
        return spells

    def carried(self, account, at, kind=None):
        """How many agents and helpers worked on the account just before that moment."""
        return sum(spell["count"] for spell in self.spells()
                   if spell["account"] == account and kind in (None, spell["kind"])
                   and spell["from"] < at <= spell["until"])

    def empties(self, account, units, used):
        """Whether that much work uses up the account's session or week before its reset."""
        session, week = used[account]
        return session + units * self.SESSION_COST * self.SESSION_HOURS > 100 or \
            week + units * self.WEEK_COST * min(self.WORK_HOURS, self.week_hours[account]) > 100

    def room_elsewhere(self, account, at, used, out=()):
        """The other accounts that could really carry one more agent, with its helpers."""
        one = {"helpers": 1 + self.HELPERS}
        return [other for other in used if other not in (account, *out)
                and not self.empties(other, self.carried(other, at) + one.get(other, 1), used)]

    def said(self):
        """The agents `cagents agent list` has on another account than they work on."""
        rows = (self.read("agent", "list", check=False).get("data") or {}).get("agents") or []
        really = {}
        for row in ledger(self.root):
            if row["event"] == "turn":
                really[row["thing"]] = self.homes[row["account"]]
        said = {row.get("name"): self.ids.get(row.get("account"), row.get("account")) for row in rows}
        return [{"thing": thing, "said": said.get(thing), "really": account}
                for thing, account in really.items() if said.get(thing) != account]

    # Two hours on

    def middle(self):
        now = self.handed
        self.before_used = {name: list(used) for name, used in self.used.items()}
        carried = {account: self.carried(account, now) for account in self.used}
        for account, units in carried.items():
            self.used[account][0] += units * self.SESSION_COST * self.ADDED_HOURS
            self.used[account][1] += units * self.WEEK_COST * self.ADDED_HOURS
        self.out = {account for account, used in self.used.items() if max(used) >= 100}
        self.by_person = None
        if not self.out:
            self.by_person = max((account for account in self.used if account != "soon"),
                                 key=lambda account: carried[account])
            if not carried[self.by_person]:
                self.by_person = "soon"
            self.used[self.by_person][0] = 100
            self.out = {self.by_person}
        for account in self.used:
            self.write_usage(account)
        self.ran_out = time.time()
        stopping = [spell["thing"] for spell in self.spells() if spell["kind"] == "agents"
                    and spell["account"] in self.out and spell["until"] == float("inf")]
        for account in self.out:
            (self.home / self.home_of(account) / "used-up").touch()
        # Those without helpers wait for a command, which asks the provider nothing.
        for thing in stopping:
            (self.root / "gates" / thing).unlink()
            self.wait(f"{thing} meets the limit", lambda: self.happened("limit", thing))
            (self.root / "gates" / thing).touch()
        self.stopping = stopping
        self.wait("what ran out goes on elsewhere", lambda: all(
            sum(row["event"] == "turn" and row.get("thing") == thing
                for row in ledger(self.root)) > 1 for thing in stopping), 90)
        time.sleep(2)
        self.moved = time.time()
        self.second_look = self.said()

    def finish(self):
        for gate in (self.root / "gates").iterdir():
            gate.unlink()

        def unfinished():
            return [thing for thing in self.things if not self.happened("done", thing)]

        started = [thing for thing in self.things if thing not in self.refused]
        self.wait("everything finishes", lambda: not set(unfinished()) & set(started),
                  self.options.night or 90)
        for thing in self.refused:
            self.steps.append({"thing": thing, "reason": "refused: " + self.refused[thing],
                               "command": "cagents agent spawn (again)"})
            self.hand_over(thing)
        self.standing = {}
        for thing in unfinished():
            if thing in self.refused:
                continue
            data = self.read("agent", "status", thing, check=False).get("data") or {}
            run = data.get("run") or {}
            self.standing[thing] = {"state": run.get("state"), "limit": data.get("limit")}
            if run.get("id"):
                self.push_on(thing, run, f"stopped: {run.get('state')}", "Go on.")
        if unfinished():
            self.wait("the rest finishes", lambda: not unfinished(), 60)

    def report(self):
        events = ledger(self.root)
        spells = self.spells()
        placed = []
        for spell in spells:
            if spell["kind"] != "agents":
                continue
            at, account = spell["from"], spell["account"]
            later = at >= self.ran_out
            used, out = (self.used, self.out) if later else (self.before_used, ())
            room = self.room_elsewhere(account, at, used, out)
            placed.append({
                "thing": spell["thing"], "account": account, "moved": later,
                "already_there": self.carried(account, at),
                "piled_on": bool(room) and self.empties(account, self.carried(account, at), used),
                "old_before_current": bool(room) and account == "old",
                "room_on": room})
        emptied = sorted({
            account for at, used, out in ((self.handed, self.before_used, ()),
                                          (self.moved, self.used, self.out))
            for account in used if account not in out
            and self.empties(account, self.carried(account, at), used)
            and self.room_elsewhere(account, at, used, out)})
        week_left = 100 - self.before_used["soon"][1]
        early = self.carried("soon", self.handed) * self.ADDED_HOURS
        late = self.carried("soon", self.moved) * (self.week_hours["soon"] - self.ADDED_HOURS)
        twice = self.twice(events)
        lost = [thing for thing in self.things if not any(
            row["headRefName"] == thing for row in seeds(self.root))]
        accounts = {}
        for account in self.used:
            moments = [spell["from"] + 0.001 for spell in spells if spell["account"] == account]
            accounts[account] = {
                kind: {"handed_over": self.carried(account, self.handed, kind),
                       "after_the_move": self.carried(account, self.moved, kind),
                       "most_at_once": max((self.carried(account, at, kind) for at in moments),
                                           default=0)} for kind in ("agents", "helpers")}
        return {
            "lost": len(lost), "launched_twice": len(twice), "emptied": len(emptied),
            "piled_on": sum(row["piled_on"] for row in placed),
            "old_before_current": sum(row["old_before_current"] for row in placed),
            "expired_unused": round(max(0, week_left - (early + late) * self.WEEK_COST), 1),
            "expired_at_best": round(week_left - 5 * self.week_hours["soon"] * self.WEEK_COST, 1),
            "resets_spent": sum(row["event"] == "reset_spent" for row in events),
            "resets_shown": self.shown, "stepped_in": len(self.steps),
            "emptied_accounts": emptied,
            "first": placed[0]["account"] if placed else None, "accounts": accounts,
            "handed_over": self.options.accounts, "ran_out": sorted(self.out),
            "used_up_by_the_person": self.by_person, "stopped_by_it": self.stopping,
            "refused": self.refused, "standing": self.standing, "twice": twice, "without": lost,
            "stepped_in_for": self.steps, "disagrees": {
                "handed_over": self.first_look, "after_the_move": self.second_look},
            "placed": placed, "ledger": events}


class Stewarded(Day):
    """A day with --steward: an automation works through ten marked items."""

    things = MARKED
    AT_ONCE = 3
    # How each item has to end, whatever the day did: what the queue says, and how many
    # runs it took. Only the one whose agent fails and the one whose branch is gone
    # may end otherwise than done, and one put away while it waited (see `put_away`).
    ENDS = {**{item: ("done", 1) for item in MARKED}, BREAKS: ("failed", 1),
            MERGED_BEFORE: ("done", 0), GONE_BEFORE: ("failed", 0)}

    def build(self):
        super().build()
        for item, (title, file, line) in MARKED.items():
            checkout = self.project / ".worktrees" / item
            git(self.project, "worktree", "add", "-q", "-b", item, str(checkout), "origin/main")
            (checkout / file).write_text(line + "\n")
            git(checkout, "add", file)
            git(checkout, "commit", "-qm", title)
            if item == GONE_BEFORE:
                continue
            git(checkout, "push", "-q", "origin", f"HEAD:refs/heads/{item}")
            opened = subprocess.run(
                [self.root / "bin/gh", "pr", "create", "-R", SLUG, "--base", "main", "--head", item,
                 "--title", title, "--body-file", "-"], cwd=checkout, input=f"{title}.\n",
                text=True, capture_output=True, env=self.environment())
            if opened.returncode:
                fail(opened.stderr)
            change_pull_request(self.root, item, statusCheckRollup=check("SUCCESS"),
                                headRefOid=git(checkout, "rev-parse", "HEAD"),
                                mergeable="MERGEABLE", mergeStateStatus="CLEAN",
                                reviewDecision="", fixtureReviewFiles=[])
        self.remove_worktree(NO_WORKTREE)
        self.fetch()

    def remove_worktree(self, item):
        git(self.project, "worktree", "remove", "--force", str(self.project / ".worktrees" / item))

    def entries(self):
        """The queue as cagents tells it, by branch."""
        answer = self.read("work", "steward")["data"]
        found = {}
        for entry in answer["items"]:
            key = entry["item"]["key"]
            name = str(next(iter(key.values())) if isinstance(key, dict) else key)
            found[name.rsplit("/", 1)[-1]] = entry
        return found

    def history(self):
        """The automation's runs, by item."""
        answer = self.read("automation", "history", self.automation)
        runs = {}
        for firing in answer["data"]["history"]["firings"]:
            work = (firing["trigger"].get("steward_queue") or {}).get("work")
            runs.setdefault(work, []).append(firing)
        return runs

    def working(self):
        """The items whose agent is at work, by the account it is on."""
        now = {}
        for row in ledger(self.root):
            if row["event"] == "turn":
                now[row["thing"]] = row["account"]
            elif row["event"] in ("done", "limit", "broke"):
                now.pop(row["thing"], None)
        return now

    def evening(self):
        self.cagents("project", "open", str(self.project))
        self.need("the second account is linked", lambda: self.cagents(
            "account", "link", "claude", str(self.home / ".claude-second"),
            check=False).returncode == 0)
        self.accounts = [account["id"] for account in self.read("account", "list")["data"]["accounts"]
                         if account["provider"] == "claude"]
        self.refresh()
        definition = self.root / "steward.json"
        definition.write_text(json.dumps({
            "name": "Steward", "prompt": "Review {branch}. [steward: {branch} {mode} {worktree}]",
            "agent": {"provider": "Claude", "account": None, "surface": "Chat", "model": "haiku",
                      "target": {"repository": str(self.project), "directory": str(self.project),
                                 "channel": None},
                      "permission_mode": None, "reasoning_effort": None},
            "steward_queue": {"scope": "project", "at_once": self.AT_ONCE},
            "session_mode": "fresh", "visibility": "headfull", "precheck": None}))
        made = self.read("automation", "create", "--definition", str(definition))["data"]["automation"]
        self.automation = made["id"]
        for item in MARKED:
            if item not in ("item-1", ASKS):
                (self.root / "gates" / item).touch()
        self.need("the board lists all ten", lambda: set(MARKED) <= {
            card["card"] for card in (self.read("work", "list", "--fresh", "--limit", "0", check=False)
                                      .get("data") or {}).get("cards", [])})
        soft = [item for item in MARKED if item not in TO_MERGE]
        self.cagents("work", "steward", "add", *soft)
        self.cagents("work", "steward", "add", "--merge", *TO_MERGE)
        for item in MARKED:  # In the order of their names.
            self.cagents("work", "steward", "move", item, "--last")
        self.cagents("automation", "enable", made["id"], "--revision", str(made["revision"]),
                     "--confirm")
        self.need("the first is finished", lambda: self.happened("done", "item-1"))
        self.need("three are at work", lambda: len(self.working()) == self.AT_ONCE)

        # Two end before their turn comes.
        merge_pull_request(self.root, MERGED_BEFORE)
        self.remove_worktree(GONE_BEFORE)
        git(self.project, "branch", "-D", GONE_BEFORE)

        # An account runs out under those on it, or every one does.
        by_account = list(self.working().values())
        self.out = sorted(self.homes) if self.options.out == "every" else [
            max(set(by_account), key=by_account.count)]
        for home in self.out:
            self.usage(home, 100)
            (self.home / home / "used-up").touch()
        self.limited = [item for item, account in self.working().items()
                        if account in self.out and item != ASKS]
        if not self.limited:
            fail("this day proves nothing: no account ran out under work")
        for item in self.limited:
            (self.root / "gates" / item).unlink()
            self.need(f"{item} meets the limit", lambda: self.happened("limit", item))
            if self.options.out == "one":
                (self.root / "gates" / item).touch()
        if self.options.out == "one":
            self.need("they go on elsewhere", lambda: all(
                self.working().get(item, self.out[0]) not in self.out
                for item in self.limited), 60)
        time.sleep(3)

    def refresh(self):
        for account in self.accounts:
            self.cagents("account", "info", "--account", account, "--refresh", check=False)

    def restart(self):
        self.before = {item: entry["state"] for item, entry in self.entries().items()}
        # Those stopped by a limit have no turn open, but their runs aren't over.
        self.cut = [item for item, state in self.before.items() if state == "running"]
        if not self.cut or "queued" not in self.before.values():
            fail(f"this day proves nothing: nothing was at work and waiting: {self.before}")
        ended = (self.daemon, self.born)
        self.end_daemon()
        if self.running():
            fail("the daemon didn't end")
        self.start()
        if (self.daemon, self.born) == ended:
            fail("the daemon that answers is the one that was ended")
        time.sleep(10)

    def channels(self):
        return {channel["id"] for channel in self.read("channel", "list")["data"]["channels"]}

    def delete_channel(self):
        """Delete the channel of a run that the restart cut into and that isn't over."""
        self.channel_of, seen = None, {}
        entries, runs = self.entries(), self.history()
        for item in self.cut:
            if entries[item].get("finished_at_unix_ms"):
                continue
            detail = self.read("automation", "run", runs[item][0]["id"])["data"]
            placement = seen[item] = detail["run"]["agent"]["placement"]
            channel = placement.get("Channel")
            if channel in self.channels():
                self.cagents("channel", "close", channel)
                if channel in self.channels():
                    fail(f"the channel of {item} is still there")
                self.channel_of = {"item": item, "run": runs[item][0]["state"]}
                return
        fail(f"this day proves nothing: no run at work has a channel to delete: {seen}")

    def finish(self):
        for home in self.out:
            self.usage(home, 5)
            (self.home / home / "used-up").unlink()
        self.refresh()
        for gate in (self.root / "gates").iterdir():
            gate.unlink()

        def settled():
            entries = self.entries()
            asked = entries.get(ASKS, {})
            if asked.get("state") == "needs_me" and not asked.get("finished_at_unix_ms") and \
                    asked.get("agent"):
                answer = self.read("agent", "requests", asked["agent"], check=False)
                for request in (answer.get("data") or {}).get("requests", []):
                    field = request["fields"][0]
                    self.theirs.append({"thing": ASKS, "command": "cagents agent answer"})
                    self.cagents("agent", "answer", asked["agent"], request["id"], "allow", "--field",
                                 f"{field['id']}={field['choices'][0]['label']}", check=False)
            return len(entries) == len(MARKED) and all(
                entry.get("finished_at_unix_ms") for entry in entries.values())

        # What is still open then is reported as stuck.
        self.wait("the queue is worked through", settled, self.options.night or 240)
        # A second run of a finished item would come after it.
        time.sleep(15)

    def over_at_start(self, events, runs):
        """The items whose run began while as many others as allowed held a place.

        A run holds its place from its claim until it is over, also while its account
        is out. Only one that waits for an answer gives its place up meanwhile.
        """
        held = [(run["created_ms"] / 1000, (run["finished_ms"] or math.inf) / 1000, item)
                for item, ran in runs.items() for run in ran]
        over = []
        for at, _, item in held:
            holding = {other for began, ended, other in held if began <= at < ended and other != item}
            others = set(holding)
            for row in events:
                if row["at"] > at:
                    break
                if row["event"] == "asked":
                    others.discard(row["thing"])
                elif row["event"] in ("turn", "answered"):
                    others |= holding & {row["thing"]}
            if len(others) >= self.AT_ONCE:
                over.append(item)
        return over

    def report(self):
        events, entries, runs = ledger(self.root), self.entries(), self.history()
        items, open_folders, shared, at_work, most = {}, {}, 0, set(), 0
        for row in events:
            if row["event"] == "turn":
                shared += any(folder == row["folder"] and item != row["thing"]
                              for item, folder in open_folders.items())
                open_folders[row["thing"]] = row["folder"]
            elif row["event"] in ("done", "broke"):
                open_folders.pop(row["thing"], None)
            if row["event"] in ("turn", "answered"):
                at_work.add(row["thing"])
            elif row["event"] in ("done", "broke", "limit", "asked"):
                at_work.discard(row["thing"])
            most = max(most, len(at_work))
        over_at_start = self.over_at_start(events, runs)
        merged = {row["headRefName"] for row in seeds(self.root) if row["state"] == "MERGED"}
        wrong = []
        for item, (end, count) in self.ENDS.items():
            entry, ran = entries.get(item, {}), runs.get(item, [])
            did = [row["event"] for row in events if row.get("thing") == item]
            state, why = entry.get("state"), entry.get("note")
            ended = bool(entry.get("finished_at_unix_ms"))
            # One that waited for its account with no process left ends with its channel.
            put_away = item == self.channel_of["item"] and state == "failed" \
                and "channel was deleted" in (why or "") \
                and did[-1:] == ["limit"] and set(did) <= {"turn", "limit"}
            end = "failed" if put_away else end
            # What the agents and the forge say, not what the queue does.
            really = put_away or ("done" in did if end == "done" and count else
                                  "broke" in did if item == BREAKS else not did)
            told = state == end and ended and bool(why or (end == "done" and count))
            over = next((at for at, event in enumerate(did) if event in ("done", "broke")), None)
            again = [] if over is None else did[over + 1:]
            place = self.project if item == NO_WORKTREE else self.project / ".worktrees" / item
            folders = {row["folder"] for row in events
                       if row["event"] == "turn" and row["thing"] == item}
            for what, stands in {
                    f"the queue says {state}, not {end} with a reason where one is due": told,
                    f"its agent's ledger tells otherwise: {did}": really,
                    f"{len(ran)} runs, not {count}": len(ran) == count,
                    f"it was worked on after it was over: {again}": not again,
                    f"its agent worked in {folders}": folders <= {str(place)},
                    "whether it was merged isn't what was asked":
                        (item in merged) == (item in (*TO_MERGE, MERGED_BEFORE) and not put_away),
                    "it was committed or merged twice":
                        max(did.count("commit"), did.count("merged")) <= 1}.items():
                if not stands:
                    wrong.append(f"{item}: {what}")
            items[item] = {
                "queue": state, "why": why, "did": did, "ended": ended,
                "accounted": told and really,
                "runs": [{"state": run["state"], "why": run.get("diagnostic"),
                          "from": run["created_ms"], "until": run["finished_ms"]} for run in ran]}
        twice = self.twice(events)
        wrong += [f"{item}: more than one conversation or start" for item in twice]
        if shared:
            wrong.append(f"two agents were at work in one folder, {shared} times")
        wrong += [f"{item}: started beside {self.AT_ONCE} others" for item in over_at_start]
        return {
            "wrong": wrong, "accounted_for": sum(told["accounted"] for told in items.values()),
            "ran_twice": len(twice), "over_at_start": over_at_start, "most_at_once": most,
            "shared_folder": shared,
            "stuck": [item for item, told in items.items() if not told["ended"]],
            "restart": self.options.restart, "out": self.out, "limited": self.limited,
            "before": self.before, "cut": self.cut, "channel_deleted": self.channel_of,
            "twice": twice, "theirs": self.theirs, "items": items, "ledger": events}


def main():
    if sys.argv[1:2] == ["work"]:
        work(*sys.argv[2:])
        return
    for name in ("CAGENTS_AGENT_AUTHORITY", "CAGENTS_AGENT_TOKEN", "CAGENTS_SESSION_TOKEN"):
        if name in os.environ:
            print("factory-day: this needs a person's shell, such as plain ssh; the inherited "
                  "agent authority was not modified", file=sys.stderr)
            raise SystemExit(77)
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("command", choices=["run"])
    parser.add_argument("--binaries", required=True)
    parser.add_argument("--restart", choices=["update", "crash", "killed", "reboot"],
                        help="how the daemon ends in the night (default: update)")
    parser.add_argument("--accounts", choices=["one-by-one", "at-once"],
                        help="spread ten things over three accounts instead, handed over so")
    parser.add_argument("--steward", action="store_true",
                        help="have an automation work through ten marked items instead")
    parser.add_argument("--out", choices=["one", "every"],
                        help="with --steward, whether one account runs out or every one")
    parser.add_argument("--surface", choices=["chat", "terminal"], default="chat")
    parser.add_argument("--limits", metavar="CALLER,TOTAL")
    parser.add_argument("--night", type=float, default=0, metavar="SECONDS",
                        help="how long cagents has, at most, before the person looks")
    parser.add_argument("--patience", type=float, default=0, metavar="SECONDS",
                        help="wait this long for cagents to send what is wrong back by itself")
    parser.add_argument("--root")
    parser.add_argument("--keep", action="store_true")
    options = parser.parse_args()
    if options.accounts and (options.restart or options.limits or options.patience):
        parser.error("--accounts has no restart, limits or patience of its own")
    if options.steward and (options.accounts or options.limits or options.patience
                            or options.surface != "chat"):
        parser.error("--steward goes only with --restart, --out and --night")
    if options.out and not options.steward:
        parser.error("--out goes with --steward")
    options.restart, options.out = options.restart or "update", options.out or "one"
    # Told to end, as by timeout(1) or a lost connection, it still ends what it started.
    for told in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(told, lambda number, _: sys.exit(128 + number))
    day = (Spread if options.accounts else Stewarded if options.steward else Day)(options)
    print(f"factory-day: {day.root}", file=sys.stderr)
    try:
        day.build()
        day.start()
        day.evening()
        if options.accounts:
            day.middle()
            day.finish()
            print(json.dumps(day.report(), indent=1))
            return
        if options.steward:
            day.restart()
            day.delete_channel()
            day.finish()
            report = day.report()
            print(json.dumps(report, indent=1))
            if report["wrong"]:
                sys.exit(1)
            return
        day.restart()
        day.night()
        look = day.look()
        day.asks = bool(look["requests"].get("data", {}).get("requests"))
        day.after = day.told(look)
        day.morning()
        print(json.dumps(day.report(), indent=1))
    finally:
        # A second one, as timeout(1) can send, doesn't cut the cleanup short.
        for told in (signal.SIGTERM, signal.SIGHUP, signal.SIGINT):
            signal.signal(told, signal.SIG_IGN)
        day.stop()
        if not options.keep:
            shutil.rmtree(day.root)


if __name__ == "__main__":
    main()
