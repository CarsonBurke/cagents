#!/usr/bin/python3
"""See a chat carry on by itself when the agents it started end, exactly once.

    tests/fixtures/agents-done.py run --binaries DIR [--scene NAME]... \\
        [--quiet SECONDS] [--root DIR] [--keep] [--window COMMAND]
    tests/fixtures/agents-done.py run --session --channel ID --binaries DIR --scene NAME
    tests/fixtures/agents-done.py prepare --live CLAUDE --root DIR
    tests/fixtures/agents-done.py run --live CLAUDE --root DIR --binaries DIR [--scene NAME]...

DIR of --binaries holds a matched `cagents` and `cagentsd`. Without --session no window
opens: a private daemon, under a root of its own in /var/tmp, does what the person's
does. Run it from a person's shell, such as plain `ssh`; it refuses an agent's.

In each scene the person starts one chat. It really runs `cagents agent spawn` for
three agents, with its own authority, says so and rests. The scenes:

  three    all three finish, a second apart
  restart  the daemon is killed and started again while all three work
  down     the daemon is killed, one finishes, and the daemon starts again; the other
           two finish once the chat was told of the first
  stop     the person stops the chat while it still works, then the agents finish:
           nothing may come. Once the person writes to it, it is told
  mixed    one finishes, one fails and one asks; the chat answers, and is told once
           more when that one finishes
  send-now the person queues a message, then stops the chat, and the agents finish.
           Once Send now lets the message go, it is told
  reopen   the person closes the chat, the agents finish, and the person opens it again:
           nothing may come. Once they write to it, it is told

The last two take what only a window does, so they need --window: a command that does
in one what AGENTS_DONE_ACTION says (queue, stop, send-now, write, close, reopen), to the
chat AGENTS_DONE_CHAT of the daemon at AGENTS_DONE_SOCKET. It keeps the chat's session in
the file AGENTS_DONE_SESSION, and AGENTS_DONE_TEXT is what to write. The host lane's
agents_done_contract is that command.

After the last one the daemon is killed and started again, and nothing told may be
told again. The daemon's own records decide: what it noted as told (work.sqlite3), its
mailbox and its runs (workspace-model.sqlite3), both opened read-only, beside the
conversation the provider saved. For every batch of ends there has to be one message
from cagents, about those agents and no other, that says what became of each and how
many haven't finished, and that reached the conversation once. --quiet is how long nothing more may come after that
(default 40, as a message waits up to 35 for more ends).

It prints one JSON object with each scene's `problems`, and exits 1 if there are any.
`waited` is how many seconds after the last end of each batch its message was written.

The agents are the offline Claude (chat-composer-claude.sh), whose `fixture-work` is this
file. --live runs the scenes, three, down and stop unless named, with the Claude
executable CLAUDE instead, on Haiku at low effort: about five short turns a scene. It
needs a root of its own that `prepare` made and a person signed in to, with the command
that prints. It reads and copies no other login, and the root is kept.

--session plays a scene in a running native-evidence session instead, for a picture;
agents-done-scene.sh does that.
"""

import sys
from pathlib import Path

sys.dont_write_bytecode = True
HERE = Path(__file__).resolve()
for _parent in HERE.parents:
    if (_parent / "scripts/fixture_home.py").is_file():
        sys.path.insert(0, str(_parent / "scripts"))
        break
from fixture_home import FIXTURE_ROOT_MARKER, require_fixture_home
import script_loader

import argparse
from contextlib import closing
import json
import os
import re
import shlex
import shutil
import signal
import sqlite3
import subprocess
import tempfile
import time

factory = script_loader.load_script("factory_day", HERE.with_name("factory-day.py"))

# How a message to a chat about its agents begins, as HEADING in work/agents_done.rs.
HEADING = "News of agents you started"
# How a message is a run's, as MESSAGE_RUN_KEY in src/agent_execution.rs.
MESSAGE_RUN = "cagents-message:"
SAYS = {"finished": "finished", "failed": "failed", "asks": "asks something"}
AGENTS = {"reader": "Read the release notes", "tester": "Run the test suite",
          "checker": "Check the links in the docs"}
SCENES = ("three", "restart", "down", "stop", "mixed")
WINDOW_SCENES = ("send-now", "reopen")
LIVE_SCENES = ("three", "down", "stop")
ENDS = {"mixed": {"tester": "failed", "checker": "asks"}}
QUESTION = {"question": "Two links redirect. Update them?", "header": "Links",
            "multiSelect": False, "options": [
                {"label": "Update", "description": "Point them at the new pages"},
                {"label": "Leave", "description": "They still work"}]}
FINISHED = {name: "finished" for name in AGENTS}


def fail(message):
    print(f"agents-done: {message}", file=sys.stderr)
    raise SystemExit(1)


# The agents' work: this file as fixture-work ----------------------------------

def held(state, name):
    return (state / "gates" / name).exists()


def work(history, turn, step):
    config = require_fixture_home("CLAUDE_CONFIG_DIR")
    prompt = sys.stdin.read()
    # A conversation knows its own part, whatever the latest prompt says. The
    # chat's comes first, as it also has those it gave its agents.
    part = re.search(r"\[(chat|agent): ([a-z0-9-]+)/([a-z]+)\]", Path(history).read_text())
    if not part:
        factory.say("Ready.")
        return
    state = config / "agents-done"
    kind, scene, name = part.groups()
    if step == "1":
        factory.note(state, event="turn", scene=scene, name=name, prompt=prompt)
    if kind == "chat":
        lead(state, scene, prompt, step)
    else:
        agent(state, scene, name, Path(history).stem, int(turn))


def lead(state, scene, prompt, step):
    cagents = (state / "cagents").read_text()

    def run(number, *arguments):
        done = subprocess.run([cagents, *arguments], text=True, capture_output=True,
                              stdin=subprocess.DEVNULL, timeout=60)
        factory.tool(f"{step}-{number}", shlex.join(("cagents", *arguments)),
                     (done.stdout or done.stderr).strip())
        if done.returncode:
            factory.note(state, event="refused", scene=scene, command=arguments,
                         why=(done.stderr or done.stdout).strip())
        return done.stdout

    if HEADING in prompt:
        answered = False
        for number, (command, agent) in enumerate(
                re.findall(r"`cagents agent (status|requests) ([0-9a-f-]+)`", prompt)):
            told = run(number, "--json", "agent", command, agent)
            if command == "requests" and told:
                request = json.loads(told)["data"]["requests"][0]
                field = request["fields"][0]
                run(f"{number}-answer", "agent", "answer", agent, request["id"], "allow",
                    "--field", f"{field['id']}={field['choices'][0]['label']}")
                answered = True
        factory.say("I read what they found and answered the question."
                    if answered else "I read what they found.")
        return
    started = [row["name"] for row in factory.ledger(state)
               if row["event"] == "started" and row["scene"] == scene]
    waiting = [name for name in AGENTS if name not in started]
    if waiting:
        name = waiting[0]
        run(0, "agent", "spawn", "--provider", "claude", "--model", "haiku", "--name", name,
            f"{AGENTS[name]}. [agent: {scene}/{name}]")
        factory.note(state, event="started", scene=scene, name=name)
    elif held(state, "chat"):
        print('{"_sleep":0.5}')
    else:
        factory.say("All three are at work. I go on when they are done.")


def agent(state, scene, name, session, turn):
    ends = ENDS.get(scene.split("-")[0], {}).get(name, "finished")
    if ends == "asks" and not os.environ.get("FIXTURE_ANSWER"):
        if not any(row["event"] == "asked" and row["session"] == session
                   for row in factory.ledger(state)):
            factory.note(state, event="asked", scene=scene, name=name, session=session)
            factory.frame(type="control_request", request_id=f"links-{session[:8]}-{turn}", request={
                "subtype": "can_use_tool", "tool_name": "AskUserQuestion",
                "tool_use_id": "ask-@TURN@", "input": {"questions": [QUESTION]}})
        print('{"_sleep":0.5}')
        return
    if held(state, name):
        print('{"_sleep":0.5}')
        return
    factory.note(state, event="ended", scene=scene, name=name)
    if ends == "failed":
        factory.say("The test runner could not start.", error=True)
    else:
        factory.say(f"{AGENTS[name]}: done.")


# What the records say ----------------------------------------------------------

def rows(path, query, *values):
    with closing(sqlite3.connect(f"{path.as_uri()}?mode=ro", uri=True, timeout=10)) as store:
        store.row_factory = sqlite3.Row
        try:
            return [dict(row) for row in store.execute(query, values)]
        except sqlite3.OperationalError as error:
            fail(f"{path.name}: {error}; this daemon may be older than what is checked")


def store(data, name):
    found = sorted(data.glob(f"**/{name}"))
    if len(found) != 1:
        fail(f"{len(found)} files named {name} in {data}, instead of one")
    return found[0]


def conversations(config):
    """Every saved conversation's messages, once each however often they were saved."""
    for path in sorted(config.glob("projects/*/*.jsonl")):
        records = {}
        for number, line in enumerate(path.read_text().splitlines()):
            try:
                record = json.loads(line)
            except ValueError:  # Cut short as its writer was killed.
                continue
            if record.get("type") in ("user", "assistant") and not record.get("isSidechain"):
                records[record.get("uuid") or number] = record
        yield list(records.values())


def text(record):
    content = (record.get("message") or {}).get("content") or ""
    if isinstance(content, str):
        return content
    return "\n".join(block["text"] for block in content if block.get("type") == "text")


def conversation(config, part):
    """The one whose first message has `part`."""
    for records in conversations(config):
        said = next((text(record) for record in records if record["type"] == "user"), "")
        if part in said:
            return records
    return []


def look(data, config, scene):
    """What the daemon noted about the scene's chat, and what its conversation has."""
    model, work = store(data, "workspace-model.sqlite3"), store(data, "work.sqlite3")
    agents = [json.loads(row["record"]) for row in rows(model, "SELECT record FROM agents")]
    runs = {}
    for row in rows(model, "SELECT id, agent, state, request, record FROM agent_runs "
                    "WHERE substr(idempotency_key, 1, ?) <> ? ORDER BY rowid",
                    len(MESSAGE_RUN), MESSAGE_RUN):
        part = re.search(rf"\[agent: {scene}/([a-z]+)\]", row["request"])
        parent = part and next((agent["origin"]["Child"]["parent"] for agent in agents
                                if agent["id"] == row["agent"]
                                and "Child" in agent["origin"]), None)
        if parent:
            runs[part[1]] = {"id": row["id"], "agent": row["agent"], "state": row["state"],
                             "parent": parent,
                             "ended": json.loads(row["record"]).get("finished_ms")}
    parents = {run["parent"] for run in runs.values()}
    if len(parents) > 1:
        fail(f"the agents of {scene} belong to {len(parents)} chats")
    parent = next(iter(parents), None)
    told = rows(work, "SELECT message, at_unix_ms AS at, posted FROM agent_news_told "
                "WHERE parent = ? ORDER BY at_unix_ms", parent)
    for telling in told:
        telling["news"] = [row["news"] for row in rows(
            work, "SELECT news FROM agent_news_known WHERE message = ?", telling["message"])]
    messages = rows(model, "SELECT id, state, body FROM messages WHERE recipient_lineage = ? AND "
                    "sender_lineage IS NULL AND sender_session IS NULL AND sender_title = 'cagents' "
                    "ORDER BY created_ms", parent)
    chat = conversation(config, f"[chat: {scene}/")
    return {"runs": runs, "told": told, "messages": messages,
            "heard": [text(record) for record in chat if record["type"] == "user"]}


def judge(seen, batches):
    """What is wrong with what was told, when each of `batches`, which names what became
    of some agents, should have been one message."""
    problems = []
    for what, found in (("noted as told", seen["told"]), ("in the mailbox", seen["messages"]),
                        ("in the conversation", [said for said in seen["heard"] if HEADING in said])):
        if len(found) != len(batches):
            problems.append(f"{len(found)} messages {what}, instead of {len(batches)}")
    if seen.get("woken", len(batches)) != len(batches):
        problems.append(f"the chat went on {seen['woken']} times, instead of {len(batches)}")
    by_run = {run["id"]: name for name, run in seen["runs"].items()}
    messages = {message["id"]: message for message in seen["messages"]}
    for number, (telling, batch) in enumerate(zip(seen["told"], batches), 1):
        about = {}
        for news in telling["news"]:
            kind, run = news.split(":")[:2]
            about[by_run.get(run, run)] = "asks" if kind == "request" else "ended"
        expected = {name: "asks" if ends == "asks" else "ended" for name, ends in batch.items()}
        if about != expected:
            problems.append(f"message {number} is noted as about {about}, instead of {expected}")
        if not telling["posted"]:
            problems.append(f"message {number} is not noted as posted")
        message = messages.get(telling["message"])
        if not message:
            problems.append(f"message {number} is not in the mailbox")
            continue
        if message["state"] == "pending":
            problems.append(f"message {number} was never delivered")
        said = {}
        for short, words in re.findall(r'^- (\S+) ".*" (.+): `cagents agent ', message["body"], re.M):
            named = [name for name, run in seen["runs"].items() if run["agent"].startswith(short)]
            said[named[0] if named else short] = words
        expected = {name: SAYS[ends] for name, ends in batch.items()}
        if said != expected:
            problems.append(f"message {number} says {said}, instead of {expected}")
        news = {name for told in batches[:number] for name in told}
        left = re.search(r"^(\d+|One) more ha(?:s|ve) not finished\.$", message["body"], re.M)
        left = 0 if not left else 1 if left[1] == "One" else int(left[1])
        if left != len(set(seen["runs"]) - news):
            problems.append(f"message {number} says that {left} have not finished, instead of "
                            f"{len(set(seen['runs']) - news)}")
        times = sum(message["body"] in heard for heard in seen["heard"])
        if times != 1:
            problems.append(f"message {number} reached the conversation {times} times")
    return problems


# The scenes --------------------------------------------------------------------

class Proof(factory.Day):
    name = "agents-done"

    def __init__(self, options):
        self.options, self.live = options, bool(options.live)
        if options.session:
            self.root = require_fixture_home("CAGENTS_EVIDENCE_FIXTURE")
            self.home = require_fixture_home("HOME")
            self.data = require_fixture_home("XDG_DATA_HOME")
            self.project = self.home / "project"
        else:
            if options.root:
                self.root = Path(options.root).resolve()
                if options.command == "prepare" or not self.live:
                    self.root.mkdir(mode=0o700)
            else:
                self.root = Path(tempfile.mkdtemp(prefix=f"{self.name}.", dir="/var/tmp"))
            if options.command == "run" and self.live:
                require_fixture_home("--root", self.root)
            else:
                (self.root / FIXTURE_ROOT_MARKER).touch(exist_ok=False)
            self.home, self.data = self.root / "home", self.root / "data"
            self.project = self.home / "atlas"
        self.config = self.home / ".claude"
        self.desk = self.config / "agents-done"
        self.things = []
        self.results = {}
        # A root that is used again has the agents of earlier runs.
        self.token = os.urandom(3).hex()
        if options.binaries:
            self.binaries = Path(options.binaries).resolve()
            for name in ("cagents", "cagentsd"):
                if not os.access(self.binaries / name, os.X_OK):
                    fail(f"{self.binaries} has no {name}")

    def environment(self):
        # A session's is native-evidence's own.
        return dict(os.environ) if self.options.session else super().environment()

    def build(self):
        fixtures = HERE.parent
        for name in ("run", "data", "config", "cache", "state", "bin/lib", "home/.config",
                     "home/.codex", "home/.claude", "home/atlas"):
            (self.root / name).mkdir(mode=0o700, parents=True, exist_ok=True)
        factory.git(self.project, "init", "-q", "--initial-branch=main")
        if self.live:
            claude = Path(self.options.live).resolve()
            if not os.access(claude, os.X_OK):
                fail(f"{claude} can't be run")
            (self.root / "bin/claude").symlink_to(claude)
            hold = self.project / "hold"
            hold.write_text("#!/bin/sh\n# Runs until the scene lets the agent $1 go on.\n"
                            f"while [ -e {shlex.quote(str(self.desk / 'gates'))}/\"$1\" ]; do sleep 1; done\n")
            hold.chmod(0o755)
            # All they may do without asking is what the scenes have them do.
            (self.project / ".claude").mkdir()
            (self.project / ".claude/settings.json").write_text(json.dumps({"permissions": {
                "allow": ["Bash(cagents agent spawn:*)", "Bash(./hold:*)"]}}))
        else:
            shutil.copy(fixtures / "chat-composer-claude.sh", self.root / "bin/claude")
            (self.root / "bin/claude").chmod(0o755)
            for name in ("fixture-home.sh", "palette.sh"):
                shutil.copy(fixtures / "lib" / name, self.root / "bin/lib" / name)
            curl = self.root / "bin/curl"
            curl.write_text('#!/bin/sh\necho "curl: (7) the fixture has no network access" >&2\nexit 7\n')
            curl.chmod(0o755)
            (self.config / "fixture-auth-status.json").write_text(json.dumps(
                {"loggedIn": True, "email": "first@example.invalid", "subscriptionType": "max"}))
            self.usage(".claude", 20)
        factory.git(self.project, "add", ".")
        factory.git(self.project, "commit", "-q", "--allow-empty", "-m", "Start Atlas")

    def equip(self):
        """What the agents' work needs."""
        (self.desk / "gates").mkdir(parents=True, exist_ok=True)
        (self.desk / "ledger.jsonl").write_text("")
        (self.desk / "cagents").write_text(str(self.binaries / "cagents"))
        if self.live:
            command = self.root / "bin/cagents"
            command.unlink(missing_ok=True)
            command.symlink_to(self.binaries / "cagents")
            return
        hook = self.config / "fixture-work"
        hook.write_text(f"#!/bin/sh\nexec /usr/bin/python3 -I {shlex.quote(str(HERE))} work \"$@\"\n")
        hook.chmod(0o755)

    # What the person and the computer do

    def hold(self, *names):
        for name in names:
            (self.desk / "gates" / name).touch()

    def release(self, *names):
        for name in names:
            (self.desk / "gates" / name).unlink()

    def must(self, what, ready, seconds=None):
        if not self.wait(what, ready, seconds or (180 if self.live else 60)):
            raise Stuck(what)

    def kill(self):
        os.kill(self.daemon, signal.SIGKILL)
        self.must("the daemon ends", lambda: not self.running(), 30)

    def prompt(self, scene):
        part = f"[chat: {self.key(scene)}/chat]"
        if not self.live:
            return f"Get the release ready with three agents, and go on when they are done. {part}"
        commands = "\n".join(shlex.join((
            "cagents", "agent", "spawn", "--provider", "claude", "--model", "haiku",
            "--reasoning-effort", "low", "--name", name,
            f"Run ./hold {name} and then answer with the one word done. [agent: {self.key(scene)}/{name}]"))
            for name in AGENTS)
        last = "Then run ./hold chat, and then" if scene == "stop" else "Then"
        return (f"Run these three commands exactly as they are, one after another:\n\n{commands}\n\n"
                f"{last} end your turn with the words: All three are at work. Do not wait for the "
                "agents or look at them. When you are told that they are done, only name them in "
                f"one line and run nothing. {part}")

    def begin(self, scene, *holds):
        self.hold(*AGENTS, *holds)
        name = f"chat-{self.key(scene)}"
        placed = ("--channel", self.options.channel) if self.options.channel else ()
        effort = ("--reasoning-effort", "low") if self.live else ()
        self.cagents("agent", "spawn", "--provider", "claude", "--model", "haiku", *effort,
                     "--project", str(self.project), *placed, "--name", name, self.prompt(scene))
        self.things.append(name)
        self.must(f"{scene}: three agents work", lambda: len(self.look(scene)["runs"]) == 3)
        return name

    def key(self, scene):
        return f"{scene}-{self.token}"

    def look(self, scene):
        seen = look(self.data, self.config, self.key(scene))
        if not self.live:
            seen["woken"] = sum(row["event"] == "turn" and HEADING in row["prompt"]
                                and (row["scene"], row["name"]) == (self.key(scene), "chat")
                                for row in factory.ledger(self.desk))
        return seen

    def rested(self, chat):
        self.must(f"{chat} rests", lambda: self.state(chat) == "succeeded")

    def ended(self, scene, name):
        """Whether the provider is done, which the daemon may not know."""
        if not self.live:
            return any(row["event"] == "ended" and (row["scene"], row["name"]) == (self.key(scene), name)
                       for row in factory.ledger(self.desk))
        said = conversation(self.config, f"[agent: {self.key(scene)}/{name}]")
        return bool(said) and (said[-1].get("message") or {}).get("stop_reason") == "end_turn"

    def window(self, scene, chat, action, text=""):
        """What the person does in a window."""
        session = self.desk / f"{scene}-session.json"
        if not session.exists():
            hosted = self.read("agent", "status", chat)["data"]["agent"]["session"]["Chat"]
            session.write_text(json.dumps(hosted))
        done = subprocess.run(shlex.split(self.options.window), text=True, capture_output=True,
                              stdin=subprocess.DEVNULL, timeout=90, env={
            **self.environment(), "AGENTS_DONE_ACTION": action, "AGENTS_DONE_TEXT": text,
            "AGENTS_DONE_CHAT": json.loads(session.read_text())["id"],
            "AGENTS_DONE_SESSION": str(session),
            "AGENTS_DONE_SOCKET": self.read("daemon", "status")["data"]["socket"]})
        if done.returncode:
            raise Stuck(f"{scene}: the window's {action}: {(done.stderr or done.stdout).strip()}")

    def told_in_window(self, scene, count):
        """Until a chat the person took over went on `count` times by itself."""
        self.must(f"{scene}: message {count}", lambda: self.look(scene)["woken"] >= count, 120)

    def nothing_told(self, scene, since):
        time.sleep(self.options.quiet)
        problems = judge(self.look(scene), [])
        if problems:
            raise Stuck(f"after {since}: " + "; ".join(problems))

    def told(self, scene, chat, count):
        """Until the chat went on `count` times by itself and rests again."""
        self.must(f"{scene}: message {count}", lambda: len(self.look(scene)["told"]) >= count, 120)
        self.must(f"{scene}: the chat reads message {count}", lambda: sum(
            HEADING in said for said in self.look(scene)["heard"]) >= count)
        self.rested(chat)

    def finish(self, scene, *names):
        for name in names:
            self.release(name)
            self.must(f"{scene}: {name} ends", lambda: self.ended(scene, name))
            time.sleep(1)

    def play(self, scene):
        """Plays it, and returns the batches the chat should have been told."""
        if scene in ("three", "restart", "down"):
            chat = self.begin(scene)
            self.rested(chat)
            if scene == "three":
                self.finish(scene, *AGENTS)
            elif scene == "restart":
                self.kill()
                self.start()
                self.finish(scene, *AGENTS)
            else:
                first, *others = AGENTS
                self.kill()
                self.finish(scene, first)
                self.start()
                self.told(scene, chat, 1)
                self.finish(scene, *others)
                self.told(scene, chat, 2)
                return [{first: "finished"}, {name: "finished" for name in others}]
            self.told(scene, chat, 1)
            return [FINISHED]
        if scene == "reopen":
            chat = self.begin(scene)
            self.rested(chat)
            self.window(scene, chat, "close")
            self.finish(scene, *AGENTS)
            self.window(scene, chat, "reopen")
            self.nothing_told(scene, "closing it and opening it again")
            self.window(scene, chat, "write", "Thanks. Say when they are done.")
            self.told_in_window(scene, 1)
            return [FINISHED]
        chat = self.begin(scene, "chat")
        if scene == "send-now":
            self.window(scene, chat, "queue", "Then draft the announcement.")
            self.window(scene, chat, "stop")
            time.sleep(2)
            self.release("chat")
            self.finish(scene, *AGENTS)
            self.nothing_told(scene, "Stop")
            self.window(scene, chat, "send-now")
            self.told_in_window(scene, 1)
            return [FINISHED]
        if scene == "stop":
            self.cagents("agent", "interrupt", chat)
            self.must("the chat stops", lambda: self.state(chat) not in ("running", "accepted"))
            self.release("chat")
            self.finish(scene, *AGENTS)
            self.nothing_told(scene, "Stop")
            self.cagents("agent", "send", chat, "Thanks, I had a look. Say when they are done.")
            self.told(scene, chat, 1)
            return [FINISHED]
        self.finish(scene, "reader", "tester")
        self.must("mixed: one asks", lambda: self.look(scene)["runs"]["checker"]["state"] == "waiting")
        self.release("chat")
        self.told(scene, chat, 1)
        self.finish(scene, "checker")
        self.told(scene, chat, 2)
        return [{"reader": "finished", **ENDS["mixed"]}, {"checker": "finished"}]

    def run(self):
        batches = {}
        for scene in self.options.scenes:
            print(f"{self.name}: {scene}", file=sys.stderr)
            try:
                batches[scene] = self.play(scene)
                time.sleep(self.options.quiet)
                problems = judge(self.look(scene), batches[scene])
            except Stuck as stuck:
                problems = [str(stuck)]
            self.results[scene] = {"problems": problems, **self.measure(scene, batches.get(scene, []))}
            for gate in (self.desk / "gates").iterdir():
                gate.unlink()
        if batches and not self.options.session:
            print(f"{self.name}: once more after another restart", file=sys.stderr)
            self.kill()
            self.start()
            time.sleep(self.options.quiet)
            for scene, expected in batches.items():
                self.results[scene]["problems"] += [
                    f"after another restart: {problem}" for problem in
                    judge(self.look(scene), expected)
                    if problem not in self.results[scene]["problems"]]

    def measure(self, scene, batches):
        seen = self.look(scene)
        refused = [] if self.live else [row for row in factory.ledger(self.desk)
                                        if row["event"] == "refused"
                                        and row["scene"] == self.key(scene)]
        waited = []
        for telling, batch in zip(seen["told"], batches):
            ends = [seen["runs"][name]["ended"] for name, how in batch.items()
                    if how != "asks" and seen["runs"][name]["ended"]]
            waited.append(round((telling["at"] - max(ends)) / 1000, 1) if ends else None)
        return {"waited": waited, "refused": refused,
                "messages": [message["body"] for message in seen["messages"]]}


class Stuck(Exception):
    """What a scene waited for in vain, or saw too early."""


def main():
    if sys.argv[1:2] == ["work"]:
        work(*sys.argv[2:])
        return
    for name in ("CAGENTS_AGENT_AUTHORITY", "CAGENTS_AGENT_TOKEN", "CAGENTS_SESSION_TOKEN"):
        if name in os.environ:
            print("agents-done: this needs a person's shell, such as plain ssh; the inherited "
                  "agent authority was not modified", file=sys.stderr)
            raise SystemExit(77)
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("command", choices=["run", "prepare"])
    parser.add_argument("--binaries")
    parser.add_argument("--scene", dest="scenes", action="append",
                        choices=(*SCENES, *WINDOW_SCENES))
    parser.add_argument("--quiet", type=float, default=40, metavar="SECONDS",
                        help="how long nothing more may come (default: 40)")
    parser.add_argument("--live", metavar="CLAUDE", help="run this Claude Code instead of the offline one")
    parser.add_argument("--session", action="store_true",
                        help="play the scene in the running native-evidence session")
    parser.add_argument("--window", metavar="COMMAND",
                        help="does what a person does in a window, for " + " and ".join(WINDOW_SCENES))
    parser.add_argument("--channel", help="the channel the chat opens in")
    parser.add_argument("--root")
    parser.add_argument("--keep", action="store_true")
    options = parser.parse_args()
    if options.command == "prepare" and not (options.live and options.root):
        parser.error("prepare needs --live and --root")
    if options.command == "run" and not options.binaries:
        parser.error("run needs --binaries")
    if options.live and not options.root:
        parser.error("--live needs the --root that prepare made")
    if options.live and "mixed" in (options.scenes or ()):
        parser.error("mixed has no live version: a model does not fail when asked to")
    if options.session and (options.live or options.root or len(options.scenes or ()) != 1
                            or options.scenes[0] in ("restart", "down")):
        parser.error("--session plays one of three, stop and mixed, offline")
    if set(WINDOW_SCENES) & set(options.scenes or ()) and (
            not options.window or options.live or options.session):
        parser.error(f"{' and '.join(WINDOW_SCENES)} need --window, offline and without --session")
    options.scenes = options.scenes or list(
        LIVE_SCENES if options.live else (*SCENES, *(WINDOW_SCENES if options.window else ())))
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    proof = Proof(options)
    if options.command == "prepare":
        proof.build()
        environment = proof.environment()
        print("Sign in once, then run the scenes with the same --root:\n\n  env "
              + shlex.join(f"{name}={environment[name]}" for name in ("HOME", "CLAUDE_CONFIG_DIR"))
              + f" {shlex.quote(str(proof.root / 'bin/claude'))} auth login")
        return
    if options.live and not (proof.config / ".credentials.json").is_file():
        fail(f"nobody signed in to {proof.config}; `prepare` prints how")
    if not (options.session or options.live):
        proof.build()
    proof.equip()
    if options.session:
        proof.run()
    else:
        print(f"agents-done: {proof.root}", file=sys.stderr)
        try:
            proof.start()
            proof.cagents("project", "open", str(proof.project))
            proof.run()
        finally:
            # A second one, as timeout(1) can send, doesn't cut the cleanup short.
            signal.signal(signal.SIGTERM, signal.SIG_IGN)
            proof.stop()
            if not (options.keep or options.live):
                shutil.rmtree(proof.root)
    print(json.dumps(proof.results, indent=1))
    if any(result["problems"] for result in proof.results.values()):
        raise SystemExit(1)


if __name__ == "__main__":
    main()
