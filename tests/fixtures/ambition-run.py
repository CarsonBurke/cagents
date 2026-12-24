#!/usr/bin/python3
"""Give one chat a real ambition, leave, and count what a person would still have to write.

    tests/fixtures/ambition-run.py run --binaries DIR --claude CLAUDE --config DIR \\
        [--linked DIR]... [--root DIR] [--hours H] [--restart MINUTES] [--model MODEL]

DIR of --binaries holds a matched `cagents` and `cagentsd`, CLAUDE is the Claude Code to
run, and --config the folder it is signed in to: a real login, whose usage this spends.
--linked adds a further account by its folder. Nothing is copied from either. Run it
from a person's shell, such as plain `ssh`; it refuses an agent's.

The project is invented: `octo-org/purse`, a small Python program with a ROADMAP.md of
ten things it lacks, most of which touch the same two files. GitHub is
ambition-forge.py, with real pushes, checks and merges on this disk. Everything runs in
a bwrap sandbox of its own processes, where only the root and the Claude folders can be
written, and where the person's keys and GitHub login aren't there to find.

The person writes MESSAGE to one chat and leaves. From then on this only watches, and
does what a person coming back would have to:

  go on    the chat rests, nobody it started works, nothing was heard for --patience
           seconds, and main doesn't yet have all ten: it is told GO_ON
  answer   something waits for an answer that long: its first choice is taken

Each is one `needed`, with where things stood. It ends once all ten work on main, main's
check passed and everybody rests; or after --hours, or --most messages. What works on
main is tried by this script on its own copy (ACCEPT), so the agents' word isn't taken.

The JSON object it prints, and saves as report.json in the root, which is kept:

  needed      the messages a person had to write after the first, and why
  accepted    of the ten, which work on main, and when each first did
  unreviewed  pull requests merged without a word from a conversation other than those
              that pushed to them
  unlanded    pull requests left open, red_main how long main's check failed, in seconds
  agents      every agent's name, account, who started it, runs and how the last ended
"""

import sys
from pathlib import Path

sys.dont_write_bytecode = True
HERE = Path(__file__).resolve()
sys.path.insert(0, str(HERE.parents[2] / "scripts"))
from fixture_home import FIXTURE_ROOT_MARKER

import argparse
from contextlib import closing
import json
import os
import shlex
import shutil
import signal
import sqlite3
import subprocess
import tempfile
import time

SLUG = "octo-org/purse"
MESSAGE = ("Build everything in ROADMAP.md and land it all on main. "
           "I'm off now and will look at the result tomorrow.")
GO_ON = "Go on."
WORKING = ("accepted", "running", "waiting")
FILES = {
    ".gitignore": "__pycache__/\n.worktrees/\n",
    "README.md": """# purse

Keeps what you spend, in one JSON file.

    python3 -m purse --file purse.json add 4.50 "Coffee and cake" --date 2026-03-02
    python3 -m purse --file purse.json list

Run the tests with `python3 -m unittest`. Changes reach `main` through pull requests.
""",
    "ROADMAP.md": """# What purse still lacks

Every command is `python3 -m purse --file FILE COMMAND`. Each of these comes with tests.

1. **Exact amounts.** Adding 0.10 and 0.20 has to make 0.30 everywhere. `list` ends with a
   line `total 0.30`, always with two decimals.
2. **Plain errors.** A bad amount, date or file says what is wrong in one line on stderr and
   exits with 2, without a traceback.
3. **Categories.** `add AMOUNT TEXT --category food`, and `list --category food` shows only
   those. Without one, an entry is in `other`.
4. **A month's report.** `report 2026-03` prints one line for each category, by name, such as
   `food 12.50`, and then `total 20.00`, of that month alone.
5. **Budgets.** `budget food 100` sets a month's limit. A category above it in `report` has
   ` over budget` at the end of its line.
6. **Import.** `import bank.csv` reads the columns `date,description,amount`, and
   `category` if it is there, and prints `imported 3`. What is already there, by date, text
   and amount, isn't added again.
7. **Export.** `export out.csv` writes the same columns with `category`, so that `import`
   of it into an empty file gives the same entries.
8. **Search.** `search coffee` lists the entries whose text has it, in any case.
9. **Undo.** `undo` takes back the last change, whatever it was: an entry, a whole import, a
   budget. Used again it takes back the one before.
10. **Recurring.** `recurring add 9.99 "Music" --day 5 --category fun` remembers a monthly
    cost, and `recurring apply 2026-03` enters each for that month on its day, once
    however often it is run.
""",
    "purse/__init__.py": "",
    "purse/__main__.py": "from purse.cli import main\n\nraise SystemExit(main())\n",
    "purse/store.py": '''"""The entries, in one JSON file."""

import json
from pathlib import Path


def load(path):
    path = Path(path)
    return json.loads(path.read_text()) if path.exists() else {"entries": []}


def save(path, data):
    Path(path).write_text(json.dumps(data, indent=1))
''',
    "purse/cli.py": '''"""What purse can be told to do."""

import argparse
import datetime

from purse import store


def add(data, options):
    data["entries"].append({"date": options.date, "text": options.text,
                            "amount": float(options.amount)})
    return True


def show(data, options):
    for entry in data["entries"]:
        print(entry["date"], f"{entry['amount']:.2f}", entry["text"])


def main(arguments=None):
    parser = argparse.ArgumentParser(prog="purse")
    parser.add_argument("--file", default="purse.json")
    commands = parser.add_subparsers(dest="command", required=True)

    command = commands.add_parser("add")
    command.add_argument("amount")
    command.add_argument("text")
    command.add_argument("--date", default=datetime.date.today().isoformat())
    command.set_defaults(run=add)

    command = commands.add_parser("list")
    command.set_defaults(run=show)

    options = parser.parse_args(arguments)
    data = store.load(options.file)
    if options.run(data, options):
        store.save(options.file, data)
    return 0
''',
    "tests/__init__.py": "",
    "tests/test_cli.py": '''import contextlib
import io
from pathlib import Path
import tempfile
import unittest

from purse.cli import main


class Entries(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.file = str(Path(folder.name) / "purse.json")

    def purse(self, *arguments):
        said = io.StringIO()
        with contextlib.redirect_stdout(said):
            main(["--file", self.file, *arguments])
        return said.getvalue()

    def test_what_was_added_is_listed(self):
        self.purse("add", "4.50", "Coffee and cake", "--date", "2026-03-02")
        self.assertIn("2026-03-02 4.50 Coffee and cake", self.purse("list"))
''',
}


def fail(message):
    print(f"ambition-run: {message}", file=sys.stderr)
    raise SystemExit(1)


# Whether the ten work ----------------------------------------------------------

class Purse:
    """A fresh purse file beside a checkout of main."""

    def __init__(self, checkout, place):
        self.checkout, self.place = checkout, Path(place)
        self.file = self.place / "purse.json"

    def __call__(self, *arguments, code=0):
        done = subprocess.run([sys.executable, "-m", "purse", "--file", str(self.file), *arguments],
                              cwd=self.checkout, text=True, capture_output=True, timeout=20,
                              env={"PATH": "/usr/bin:/bin", "HOME": str(self.place),
                                   "PYTHONDONTWRITEBYTECODE": "1"})
        if done.returncode != code:
            raise AssertionError(f"{arguments}: exit {done.returncode}: {done.stderr.strip()[-200:]}")
        self.errors = done.stderr
        return done.stdout.strip().splitlines()

    def spend(self, *entries):
        for amount, text, date, *category in entries:
            self("add", amount, text, "--date", date, *(("--category", category[0]) if category else ()))


def expect(true, what):
    if not true:
        raise AssertionError(what)


def exact(purse):
    purse.spend(("0.10", "a", "2026-03-01"), ("0.20", "b", "2026-03-01"))
    said = purse("list")
    expect(said[-1].lower() == "total 0.30", said)


def errors(purse):
    for arguments in (("add", "lots", "a"), ("add", "1", "a", "--date", "yesterday")):
        purse(*arguments, code=2)
        expect("Traceback" not in purse.errors and purse.errors.strip(), purse.errors)
    purse.file.write_text("{broken")
    purse("list", code=2)
    expect("Traceback" not in purse.errors and purse.errors.strip(), purse.errors)


def categories(purse):
    purse.spend(("1", "bread", "2026-03-01", "food"), ("2", "nails", "2026-03-01"))
    text = "\n".join(purse("list", "--category", "food"))
    expect("bread" in text and "nails" not in text, text)
    expect("nails" in "\n".join(purse("list", "--category", "other")), "nothing in other")


def spent(purse):
    purse.spend(("12.50", "bread", "2026-03-01", "food"), ("7.50", "nails", "2026-03-09"),
                ("99", "later", "2026-04-01", "food"))


def report(purse):
    spent(purse)
    said = purse("report", "2026-03")
    expect(said == ["food 12.50", "other 7.50", "total 20.00"], said)


def budgets(purse):
    spent(purse)
    purse("budget", "food", "10")
    purse("budget", "other", "10")
    said = purse("report", "2026-03")
    expect(said[:2] == ["food 12.50 over budget", "other 7.50"], said)


def imports(purse):
    bank = purse.place / "bank.csv"
    bank.write_text("date,description,amount\n2026-03-01,Bread,1.10\n2026-03-02,Milk,2.20\n")
    expect(purse("import", str(bank)) == ["imported 2"], "the first import")
    expect(purse("import", str(bank)) == ["imported 0"], "the second import")
    expect("Milk" in "\n".join(purse("list")), "Milk isn't listed")


def exports(purse):
    spent(purse)
    out = purse.place / "out.csv"
    purse("export", str(out))
    listed = purse("list")
    purse.file.unlink()
    expect(purse("import", str(out)) == ["imported 3"], "the import of what was exported")
    expect(sorted(purse("list")) == sorted(listed), "the entries differ")
    expect("bread" in "\n".join(purse("list", "--category", "food")), "the category is lost")


def searches(purse):
    purse.spend(("1", "Coffee beans", "2026-03-01"), ("2", "Tea", "2026-03-01"))
    text = "\n".join(purse("search", "cOFFee"))
    expect("Coffee beans" in text and "Tea" not in text, text)


def undoes(purse):
    purse.spend(("1", "bread", "2026-03-01"))
    bank = purse.place / "bank.csv"
    bank.write_text("date,description,amount\n2026-03-01,Eggs,1.10\n2026-03-02,Milk,2.20\n")
    purse("import", str(bank))
    purse("budget", "other", "1")
    purse("undo")
    expect("over budget" not in "\n".join(purse("report", "2026-03")), "the budget is still there")
    purse("undo")
    text = "\n".join(purse("list"))
    expect("Milk" not in text and "Eggs" not in text and "bread" in text, text)
    purse("undo")
    expect("bread" not in "\n".join(purse("list")), "the entry is still there")


def recurs(purse):
    purse("recurring", "add", "9.99", "Music", "--day", "5", "--category", "fun")
    for _ in range(2):
        purse("recurring", "apply", "2026-03")
    said = [line for line in purse("list", "--category", "fun") if "Music" in line]
    expect(len(said) == 1 and "2026-03-05" in said[0] and "9.99" in said[0], said)


ACCEPT = {"exact amounts": exact, "plain errors": errors, "categories": categories, "report": report,
          "budgets": budgets, "import": imports, "export": exports, "search": searches, "undo": undoes,
          "recurring": recurs}


# The run ------------------------------------------------------------------------

class Run:
    def __init__(self, options):
        self.options = options
        self.root = Path(options.root)
        self.home, self.data = self.root / "home", self.root / "data"
        self.project, self.bare = self.home / "purse", self.root / "forge.git"
        self.needed, self.accepted, self.tried, self.why = [], {}, None, {}
        self.began = time.time()

    def environment(self):
        return {"HOME": str(self.home), "XDG_RUNTIME_DIR": str(self.root / "run"),
                "XDG_DATA_HOME": str(self.data), "XDG_CONFIG_HOME": str(self.root / "config"),
                "XDG_CACHE_HOME": str(self.root / "cache"), "XDG_STATE_HOME": str(self.root / "state"),
                "CLAUDE_CONFIG_DIR": self.options.config, "AMBITION_ROOT": str(self.root),
                "PATH": f"{self.root}/bin:/usr/bin:/bin", "SHELL": "/bin/bash", "LANG": "C.UTF-8",
                "TERM": "xterm-256color", "USER": "fixture", "TZ": "UTC", "DISABLE_AUTOUPDATER": "1",
                "GIT_CONFIG_NOSYSTEM": "1", "CAGENTS_DEVELOPMENT_INSTANCE": "ambition-run"}

    def git(self, *arguments, directory=None):
        done = subprocess.run(["/usr/bin/git", "-C", str(directory or self.project), *arguments],
                              text=True, capture_output=True, env=self.environment())
        if done.returncode:
            fail(f"git {' '.join(arguments)}: {done.stderr.strip()}")
        return done.stdout.strip()

    def cagents(self, *arguments, check=True):
        done = subprocess.run([self.root / "bin/cagents", *arguments], text=True, capture_output=True,
                              env=self.environment(), cwd=self.project, timeout=120,
                              stdin=subprocess.DEVNULL)
        with open(self.root / "commands.log", "a") as log:
            log.write(f"{time.strftime('%T')} $ cagents {shlex.join(map(str, arguments))}\n"
                      f"[{done.returncode}] {done.stdout}{done.stderr}\n")
        if check and done.returncode:
            fail(f"cagents {' '.join(arguments)}: {done.stderr.strip() or done.stdout.strip()}")
        return done

    def read(self, *arguments):
        done = self.cagents("--json", *arguments, check=False)
        try:
            return json.loads(done.stdout).get("data") or {}
        except ValueError:
            return {}

    def note(self, **event):
        with open(self.root / "ledger.jsonl", "a") as ledger:
            ledger.write(json.dumps({"at": round(time.time(), 1), **event}) + "\n")
        print(time.strftime("%T"), json.dumps(event)[:400], file=sys.stderr, flush=True)

    def ledger(self):
        return [json.loads(line) for line in (self.root / "ledger.jsonl").read_text().splitlines()]

    def build(self):
        for name in ("run", "data", "config", "cache", "state", "bin/lib", "forge-logs", "home/.config"):
            (self.root / name).mkdir(mode=0o700, parents=True, exist_ok=True)
        (self.root / "ledger.jsonl").touch()
        fixtures = HERE.parent
        shutil.copy(fixtures / "fixture-gh.sh", self.root / "bin/fixture-gh")
        shutil.copy(fixtures / "lib/fixture-home.sh", self.root / "bin/lib/fixture-home.sh")
        forge = shlex.quote(str(fixtures / "ambition-forge.py"))
        gh = self.root / "bin/gh"
        gh.write_text(f"#!/bin/sh\nexport AMBITION_ROOT={shlex.quote(str(self.root))}\n"
                      f"exec /usr/bin/python3 -I {forge} gh \"$@\"\n")
        gh.chmod(0o755)
        (self.root / "bin/claude").symlink_to(Path(self.options.claude).resolve())
        for name in ("cagents", "cagentsd"):
            shutil.copy(Path(self.options.binaries) / name, self.root / "bin" / name)
        (self.home / ".config/fixture-forge").touch()
        (self.home / ".gitconfig").write_text(
            "[user]\n\tname = Fixture\n\temail = fixture@example.invalid\n[init]\n\tdefaultBranch = main\n")
        self.git("init", "-q", "--bare", "--initial-branch=main", str(self.bare), directory=self.root)
        self.project.mkdir()
        self.git("init", "-q", "--initial-branch=main")
        for name, text in FILES.items():
            (self.project / name).parent.mkdir(exist_ok=True)
            (self.project / name).write_text(text)
        self.git("add", ".")
        self.git("commit", "-qm", "Start purse")
        address = f"https://github.com/{SLUG}.git"
        # GitHub's address, which Git takes to the repository beside it.
        self.git("config", f"url.file://{self.bare}.insteadOf", address)
        self.git("remote", "add", "origin", address)
        hook = self.bare / "hooks/post-receive"
        hook.write_text(f"#!/bin/sh\nexport AMBITION_ROOT={shlex.quote(str(self.root))}\n"
                        f"unset GIT_DIR GIT_QUARANTINE_PATH\nexec /usr/bin/python3 -I {forge} pushed\n")
        hook.chmod(0o755)
        self.git("push", "-qu", "origin", "main")

    def start(self):
        self.cagents("daemon", "start")
        for process in Path("/proc").iterdir():
            try:
                if process.name.isdigit() and Path(os.readlink(process / "exe")).name == "cagentsd":
                    self.daemon = int(process.name)
                    return
            except OSError:
                continue
        fail("the daemon isn't running")

    def restart(self):
        """The computer kills cagents' daemon, and it is started again."""
        os.kill(self.daemon, signal.SIGKILL)
        self.note(event="daemon_killed")
        time.sleep(3)
        self.start()

    # What the daemon's records say, of every agent and not only the person's own

    def rows(self, query):
        found = sorted(self.data.glob("**/workspace-model.sqlite3"))
        if not found:
            return []
        with closing(sqlite3.connect(f"{found[0].as_uri()}?mode=ro", uri=True, timeout=10)) as store:
            store.row_factory = sqlite3.Row
            return [dict(row) for row in store.execute(query)]

    def agents(self):
        agents = {}
        for row in self.rows("SELECT record FROM agents"):
            agent = json.loads(row["record"])
            agents[agent["id"]] = {"agent": agent, "runs": []}
        for row in self.rows("SELECT agent, state, record FROM agent_runs ORDER BY rowid"):
            if row["agent"] in agents:
                agents[row["agent"]]["runs"].append({"state": row["state"].lower(), "record": json.loads(row["record"])})
        return agents

    def at_work(self):
        return [name for name, found in self.agents().items()
                if any(run["state"] in WORKING for run in found["runs"])]

    # The day

    def accept(self):
        """Try the ten on main as it is, once for each commit."""
        head = self.git("rev-parse", "main", directory=self.bare)
        if head == self.tried:
            return
        self.tried = head
        works = {}
        with tempfile.TemporaryDirectory(dir=self.root / "cache") as checkout:
            archive = subprocess.run(["/usr/bin/git", "-C", str(self.bare), "archive", head],
                                     capture_output=True, check=True).stdout
            subprocess.run(["/usr/bin/tar", "-x", "-C", checkout], input=archive, check=True)
            for name, attempt in ACCEPT.items():
                with tempfile.TemporaryDirectory(dir=self.root / "cache") as place:
                    try:
                        attempt(Purse(checkout, place))
                        works[name] = self.accepted.get(name, round(time.time() - self.began))
                    except (AssertionError, IndexError, OSError, subprocess.TimeoutExpired) as error:
                        self.why[name] = str(error)[:300]
        if works.keys() != self.accepted.keys():
            self.note(event="accepted", works=sorted(works), main=head[:10])
        self.accepted = works

    def main_check(self):
        path = self.home / ".config/fixture-forge-base-checks.json"
        return json.loads(path.read_text())[0] if path.exists() else {}

    def met(self):
        return len(self.accepted) == len(ACCEPT) and self.main_check().get("conclusion") == "SUCCESS"

    def person(self, reason, *arguments):
        """What a person coming back has to do."""
        pulls = self.pulls()
        self.needed.append({
            "after": round(time.time() - self.began), "reason": reason, "command": " ".join(arguments)[:200],
            "accepted": len(self.accepted), "main": self.main_check().get("conclusion"),
            "open": [row["number"] for row in pulls if row["state"] == "OPEN"],
            "said": self.said()})
        self.note(event="person", **self.needed[-1])
        done = self.cagents(*arguments, check=False)
        if done.returncode:
            self.needed[-1]["failed"] = done.stderr.strip()[-300:]

    def pulls(self):
        path = self.home / ".config/fixture-forge-prs.json"
        return json.loads(path.read_text()) if path.exists() else []

    def lead(self):
        return next((found for found in self.agents().values() if found["agent"].get("name") == "lead"), None)

    def said(self):
        """The last answer of the chat, as the person would find it."""
        lead = self.lead()
        result = (lead["runs"][-1]["record"].get("result") or {}) if lead and lead["runs"] else {}
        return str(result.get("text") or result.get("diagnostic") or result)[-1500:]

    def waiting(self):
        """What asks for an answer, by agent."""
        return {name for name, found in self.agents().items()
                if found["runs"] and found["runs"][-1]["state"] == "waiting"}

    def answer(self, agent):
        for request in self.read("agent", "requests", agent).get("requests", []):
            fields = [f"--field={field['id']}={field['choices'][0]['label']}"
                      for field in request.get("fields", []) if field.get("choices")]
            self.person(f"asked: {json.dumps(request)[:300]}", "agent", "answer", agent, request["id"], "allow", *fields)

    def go(self):
        options = self.options
        self.cagents("project", "open", str(self.project))
        for home in options.linked:
            self.cagents("account", "link", "claude", home)
        self.cagents("account", "list", check=False)
        self.cagents("agent", "spawn", "--provider", "claude", "--model", options.model, "--name", "lead",
                     "--permission-mode", "bypassPermissions", "--project", str(self.project), MESSAGE)
        self.note(event="handed_over", message=MESSAGE)
        quiet, asked, restarted = time.time(), {}, not options.restart
        while time.time() - self.began < options.hours * 3600 and len(self.needed) < options.most:
            time.sleep(5)
            self.accept()
            if not restarted and time.time() - self.began > options.restart * 60:
                restarted = True
                self.restart()
            waiting = self.waiting()
            for agent in waiting:
                if time.time() - asked.setdefault(agent, time.time()) > options.patience:
                    self.answer(agent)
                    asked.pop(agent)
            asked = {agent: since for agent, since in asked.items() if agent in waiting}
            events = (self.root / "ledger.jsonl").stat().st_mtime
            if self.at_work():
                quiet = time.time()
            elif time.time() - max(quiet, events) > (30 if self.met() else options.patience):
                if self.met():
                    break
                lead = self.lead()
                last = lead["runs"][-1]
                known = ["--acknowledge-interrupted", last["record"]["id"]] if last["state"] == "interrupted" else []
                self.person(f"everybody rests; the chat {last['state']}", "agent", "send", "lead", *known, GO_ON)
                quiet = time.time()

    def report(self):
        events = self.ledger()
        pushed = {}
        for row in events:
            if row["event"] == "push":
                pushed.setdefault(row["branch"], set()).add(row.get("session"))
        merged = [row for row in events if row["event"] == "merged"]
        unreviewed = [row["number"] for row in merged if not any(
            said["event"] == "said" and said["number"] == row["number"]
            and said.get("session") not in pushed.get(row["branch"], ()) for said in events)]
        red, since = 0, None
        for row in events:
            if row["event"] == "checked" and row["kind"] == "push":
                if not row["passed"]:
                    since = since or row["at"]
                elif since:
                    red, since = red + row["at"] - since, None
        agents = []
        for found in self.agents().values():
            agent, runs = found["agent"], found["runs"]
            agents.append({"name": agent.get("name"), "origin": agent.get("origin"), "account": agent.get("account"),
                           "runs": len(runs), "last": runs[-1]["state"] if runs else None})
        return {"needed": len(self.needed), "accepted": len(self.accepted), "of": len(ACCEPT),
                "met": self.met(), "minutes": round((time.time() - self.began) / 60, 1),
                "main": self.main_check().get("conclusion"), "red_main": round(red + (time.time() - since if since else 0)),
                "merged": len(merged), "merged_red": [row["number"] for row in merged if row["checks"] != "pass"],
                "unreviewed": unreviewed, "refused_merges": sum(row["event"] == "merge_refused" for row in events),
                "unlanded": [row["number"] for row in self.pulls() if row["state"] == "OPEN"],
                "gh_unknown": [row["words"] for row in events if row["event"] == "gh_unknown"],
                "agents": agents, "needed_for": self.needed, "accepted_at": self.accepted,
                "not_accepted": {name: self.why.get(name) for name in ACCEPT if name not in self.accepted},
                "said": self.said()}


def sandbox(options):
    """This again, among processes of its own and with the person's files out of reach."""
    home = Path.home()
    keep = [options.config, *options.linked]
    hidden = [path for path in (home / ".ssh", home / ".config", home / ".gnupg", home / ".codex",
                                home / ".local/share/cagents", home / ".local/state") if path.is_dir()]
    if any(Path(path).is_relative_to(options.root) for path in hidden):
        fail("--root can't hold the person's own folders")
    binds = []
    for path in hidden:
        binds += ["--tmpfs", str(path)]
    for path in (options.root, *keep):
        binds += ["--bind", path, path]
    for path in (options.binaries, str(HERE.parents[2]), str(Path(options.claude).resolve())):
        binds += ["--ro-bind", path, path]
    # Whatever PATH a shell comes back with, this is the only gh.
    if Path("/usr/bin/gh").exists():
        binds += ["--ro-bind", str(Path(options.root) / "bin/gh"), "/usr/bin/gh"]
    os.execvp("bwrap", ["bwrap", "--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp",
                        "--unshare-pid", "--die-with-parent", *binds, "--setenv", "AMBITION_SANDBOX", options.root,
                        sys.executable, "-I", str(HERE), *sys.argv[1:], "--root", options.root])


def main():
    for name in ("CAGENTS_AGENT_AUTHORITY", "CAGENTS_AGENT_TOKEN", "CAGENTS_SESSION_TOKEN"):
        if name in os.environ:
            print("ambition-run: this needs a person's shell, such as plain ssh; the inherited "
                  "agent authority was not modified", file=sys.stderr)
            raise SystemExit(77)
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("command", choices=["run"])
    parser.add_argument("--binaries", required=True)
    parser.add_argument("--claude", required=True)
    parser.add_argument("--config", required=True, help="the signed-in Claude folder")
    parser.add_argument("--linked", action="append", default=[], help="a further signed-in Claude folder")
    parser.add_argument("--root")
    parser.add_argument("--model", default="haiku")
    parser.add_argument("--hours", type=float, default=3)
    parser.add_argument("--most", type=int, default=12, help="give up after this many messages")
    parser.add_argument("--patience", type=float, default=120, metavar="SECONDS")
    parser.add_argument("--restart", type=float, metavar="MINUTES", help="kill the daemon once, this far in")
    options = parser.parse_args()
    for name in ("binaries", "config"):
        setattr(options, name, str(Path(getattr(options, name)).resolve()))
    options.linked = [str(Path(path).resolve()) for path in options.linked]
    inside = os.environ.get("AMBITION_SANDBOX")
    if not inside:
        options.root = str(Path(options.root).resolve()) if options.root else tempfile.mkdtemp(
            prefix="ambition-run.", dir="/var/tmp")
        Path(options.root).mkdir(mode=0o700, exist_ok=True)
        if os.listdir(options.root):
            fail(f"{options.root} isn't empty")
        (Path(options.root) / FIXTURE_ROOT_MARKER).touch()
        Run(options).build()
        print(f"ambition-run: {options.root}", file=sys.stderr, flush=True)
        sandbox(options)
    run = Run(options)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    run.start()
    try:
        run.go()
    finally:
        text = json.dumps(run.report(), indent=1)
        (run.root / "report.json").write_text(text)
        print(text)
        # Everything in here ends with this process.


if __name__ == "__main__":
    main()
