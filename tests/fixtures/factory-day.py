#!/usr/bin/python3
"""Hand over ten things, close the app, and see what is left in the morning.

Runs cagents' whole path from "do these ten" to ten merged pull requests
against private stand-ins, and counts what it cost the person:

    tests/fixtures/factory-day.py run --binaries DIR \\
        [--restart update|crash|killed|reboot] [--surface chat|terminal] \\
        [--limits CALLER,TOTAL] [--night SECONDS] [--patience SECONDS] \\
        [--root DIR] [--keep]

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
import json
import os
import re
import shutil
import signal
import subprocess
import tempfile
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


def work(history, turn, step):
    config = require_fixture_home("CLAUDE_CONFIG_DIR")
    root = next(parent for parent in config.parents if (parent / "ledger.jsonl").exists())
    prompt = sys.stdin.read()
    # A conversation knows its own task, whatever the latest prompt says.
    told = re.search(r"\[thing: ([a-z0-9-]+)\]", Path(history).read_text())
    if not told:
        say("Ready.")
        return
    thing = told[1]
    title, file, line = THINGS[thing]
    session = Path(history).stem
    if step == "1":
        note(root, event="turn", thing=thing, session=session, account=config.name,
             turn=int(turn), task=f"[thing: {thing}]" in prompt, prompt=prompt[:120])
    project = root / "home/atlas"
    checkout = project / ".worktrees" / thing
    # Waiting for a long command or for the person asks the provider nothing.
    waits = checkout.exists() and ((root / "gates" / thing).exists() or (
        thing == "question" and step != "1" and not os.environ.get("FIXTURE_ANSWER")))
    if (config / "used-up").exists() and not waits:
        note(root, event="limit", thing=thing, session=session, account=config.name)
        resets = int(time.time()) + 4 * 3600
        frame(type="rate_limit_event", uuid="work-limit-@TURN@", session_id=session,
              rate_limit_info={"status": "rejected", "resetsAt": resets,
                               "rateLimitType": "five_hour", "utilization": 1.0,
                               "unifiedWindows": {"five_hour": {
                                   "utilization": 1.0, "resetsAt": resets}},
                               "isUsingOverage": False})
        say("You've hit your session limit · resets 3am (UTC)", error=True)
        return

    if not checkout.exists():
        # Each writes its branch to the repository's own config, whose lock Git doesn't wait for.
        with open(root / "worktrees.lock", "w") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            git(project, "worktree", "add", "-q", "-b", thing, str(checkout), "origin/main")
        note(root, event="worktree", thing=thing, session=session)
        tool(step, f"git worktree add -b {thing} .worktrees/{thing} origin/main", "")
        return

    if thing == "question" and not git(checkout, "log", "--format=%s", "origin/main..HEAD"):
        answer = os.environ.get("FIXTURE_ANSWER")
        if not answer:
            asked = [event for event in ledger(root) if event["event"] == "asked"
                     and (event["session"], event["turn"]) == (session, int(turn))]
            if not asked:
                note(root, event="asked", thing=thing, session=session, turn=int(turn))
                frame(type="control_request", request_id=f"question-{session[:8]}-@TURN@", request={
                    "subtype": "can_use_tool", "tool_name": "AskUserQuestion",
                    "tool_use_id": "ask-@TURN@", "input": {"questions": [QUESTION]}})
            print('{"_sleep":0.5}')
            return
        response = json.loads(answer)["response"].get("response") or {}
        chosen = (response.get("updatedInput") or {}).get("answers") or {}
        if response.get("behavior") != "allow" or not chosen:
            say("I left the ranking alone, since you didn't choose.")
            return
        line = line.format(answer=next(iter(chosen.values())))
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

    note(root, event="done", thing=thing, session=session)
    say(f"{pull_request['url']} is ready.")


# The day ----------------------------------------------------------------------

class Day:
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
        self.daemon, self.refusal = None, None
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
        for name, email in ((".claude", "first"), (".claude-second", "second")):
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
            for thing in THINGS}

    def fetch(self):
        git(self.project, "fetch", "-q", f"file://{self.root}/forge.git",
            "+refs/heads/*:refs/remotes/origin/*")

    def usage(self, config, percent):
        """What an account says is used, in Claude's own shape."""
        report = json.loads((HERE.parents[2] / "fixtures/accounts/claude-get-usage.json").read_text())
        resets = time.strftime("%Y-%m-%dT%H:%M:%S+00:00", time.gmtime(time.time() + 4 * 3600))
        week = time.strftime("%Y-%m-%dT%H:%M:%S+00:00", time.gmtime(time.time() + 5 * 86400))
        limits = report["rate_limits"]
        limits["five_hour"].update(utilization=percent, resets_at=resets)
        limits["seven_day"].update(utilization=30, resets_at=week)
        for row in limits.get("limits", []):
            session = row["group"] == "session"
            row.update(percent=percent if session else 30, resets_at=resets if session else week)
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
        # A provider outlives its daemon until its agent is closed.
        for thing in THINGS:
            self.cagents("agent", "close", thing, check=False)
        allowed = self.cagents("--json", "daemon", "preflight", check=False)
        if allowed.returncode == 0:
            self.cagents("daemon", "stop", "--confirm",
                         json.dumps(json.loads(allowed.stdout)["data"]["capability"]), check=False)
        if not self.wait("the daemon stops", lambda: not self.running(), 30) and self.running():
            os.kill(self.daemon, signal.SIGTERM)
        for process in self.everything():
            print(f"factory-day: ending {process}, left behind", file=sys.stderr)
            os.kill(process, signal.SIGTERM)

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
        title = THINGS[thing][0]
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

    def restart(self):
        self.before = self.told(self.look())
        self.count_consoles("before")
        if self.options.restart == "update":
            self.cagents("daemon", "prepare-upgrade", "--yes")
        elif self.options.restart == "crash":
            os.kill(self.daemon, signal.SIGKILL)
        else:
            for process in self.everything():
                os.kill(process, signal.SIGKILL)
            self.wait("everything ends", lambda: not list(self.everything()), 30)
            if self.options.restart == "reboot":
                (self.root / "boot_id").write_text(f"{uuid.uuid4()}\n")
                # The runtime directory is a tmpfs, which a boot begins empty.
                shutil.rmtree(self.root / "run")
                (self.root / "run").mkdir(mode=0o700)
        self.wait("the daemon ends", lambda: not self.running(), 30)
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
        pull_request = next(row for row in seeds(self.root)
                            if row["headRefName"] == thing and row["state"] == "OPEN")
        bare = self.root / "forge.git"
        merged = git(bare, "merge-tree", "--write-tree", "main", thing, check=False)
        if merged.returncode:
            change_pull_request(self.root, thing, mergeable="CONFLICTING", mergeStateStatus="DIRTY")
            return False
        commit = git(bare, "commit-tree", merged.stdout.split()[0], "-p", "main", "-p", thing,
                     "-m", f"{pull_request['title']} (#{pull_request['number']})")
        git(bare, "update-ref", "refs/heads/main", commit)
        change_pull_request(self.root, thing, state="MERGED",
                            mergedAt=time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()))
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

    def report(self):
        events = ledger(self.root)
        twice = [thing for thing in THINGS
                 if len({row["session"] for row in events
                         if row.get("thing") == thing and row["event"] == "turn"}) > 1
                 or sum(row["event"] == "turn" and row["thing"] == thing and row["task"]
                        for row in events) > 1]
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
    parser.add_argument("--restart", choices=["update", "crash", "killed", "reboot"], default="update")
    parser.add_argument("--surface", choices=["chat", "terminal"], default="chat")
    parser.add_argument("--limits", metavar="CALLER,TOTAL")
    parser.add_argument("--night", type=float, default=0, metavar="SECONDS",
                        help="how long cagents has, at most, before the person looks")
    parser.add_argument("--patience", type=float, default=0, metavar="SECONDS",
                        help="wait this long for cagents to send what is wrong back by itself")
    parser.add_argument("--root")
    parser.add_argument("--keep", action="store_true")
    options = parser.parse_args()
    # Told to end, as by timeout(1), it still ends what it started.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    day = Day(options)
    print(f"factory-day: {day.root}", file=sys.stderr)
    day.build()
    day.start()
    try:
        day.evening()
        day.restart()
        day.night()
        look = day.look()
        day.asks = bool(look["requests"].get("data", {}).get("requests"))
        day.after = day.told(look)
        day.morning()
        print(json.dumps(day.report(), indent=1))
    finally:
        # A second one, as timeout(1) can send, doesn't cut the cleanup short.
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        day.stop()
        if not options.keep:
            shutil.rmtree(day.root)


if __name__ == "__main__":
    main()
