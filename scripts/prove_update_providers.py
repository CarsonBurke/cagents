"""Offline Codex, Antigravity, Muse and Oh My Pi that count their work.

`scripts/torture-restart` counts what a fake `claude` was asked and finished in
`ROOT/ledger.jsonl`. `install()` puts counting stand-ins for the other
providers beside it, so `scripts/prove-update` can hold the same numbers
against them. Each is the repository's offline peer for that provider
(tests/fixtures), unchanged and kept under `ROOT/libexec/PROVIDER/peer`, with
its handling of prompts replaced by this module's; `ROOT/scripts` holds the
copy they run.

A prompt may hold any number of

    [torture-prompt: TOKEN steps=N sleep=S approve=bash]
    [torture-mail: TOKEN]

(Codex also takes `cache=5m`, to say that the prompt is cached, after which the
service stops it once it is idle for five minutes, and `then=exit`, to end by
itself after the turn) and a turn works through each in order: N commands of S seconds, whose output
is `step-1-TOKEN` to `step-N-TOKEN`, the permission it asks for, if any, and
the message `Completed prompt TOKEN in N steps.` A prompt with neither counts
as `other`, as in torture-restart. One starting with a slash is the peer's.

Rows are torture-restart's, with the provider's name:

    prompt_start, mail_received     the text reached the conversation
    prompt_done, mail_done          its last message was sent
    prompt_stopped, mail_stopped    the client stopped the turn first
    approval_asked, _answered       with `behavior` (allow, deny, cancelled) and
                                    the client's own `decision`
    approval_skipped                the peer shows no way to ask (omp)
    prompt_cut, mail_cut            the provider's input or output ended first,
                                    which ends the provider
    prompt_resumed, mail_resumed    a later process of the conversation was
                                    asked to carry on, and did from `step`

A provider killed outright writes nothing, so a cut turn is, in general, a
start without a done, a stop or a resumption that finished. What a
conversation left unfinished is kept in `ROOT/provider-work`, where the
conversation's next process finds it, as a real one finds its history.

Each also keeps the provider's own record of the conversation: Codex's rollout,
Antigravity's and Muse's logs, Oh My Pi's session file. The service settles a
cut Codex turn by its rollout, and `cagents transcript` reads the first three,
where every finished step is found once.
"""

from __future__ import annotations

import sys

sys.dont_write_bytecode = True

import ast
from contextlib import contextmanager
import copy
from dataclasses import asdict, dataclass
import fcntl
import importlib.util
import json
import os
from pathlib import Path
import re
import subprocess
import threading
import time
import types
import uuid

from fixture_home import (
    FIXTURE_ROOT_MARKER,
    atomic_fixture_write,
    open_fixture_write,
    require_fixture_home,
    unlink_fixture_file,
)

PROVIDERS = ("codex", "agy", "muse", "omp")

ASKED = re.compile(r"\[torture-(prompt|mail):\s*([A-Za-z0-9._-]+)([^\]]*)\]")
OPTION = re.compile(r"([a-z0-9_-]+)=([A-Za-z0-9._:-]+)")
REPLY_BACK = re.compile(r"reply-back=([A-Za-z0-9._-]+)")
REPLY_MSG_ID = re.compile(r"cagents reply ([0-9a-f-]+)")
RETRYABLE_CLI_NEEDLES = (
    "not running",
    "connection",
    "closed",
    "refused",
    "starting",
    "stopping",
    "timed out",
    "timeout",
    "unavailable",
    "broken pipe",
)
# What every message cagents sends to have a cut turn go on says
# (CONTINUE_AFTER_CUT and its neighbours in src/chat.rs).
CARRY_ON = re.compile(r"\bcarry on (?:with the task )?from where you left off\b")

STARTED = {"prompt": "prompt_start", "mail": "mail_received", "other": "other_start"}


def append_ledger(root, **fields):
    """One row of the ledger, exactly as torture-restart writes its own."""
    path = Path(root) / "ledger.jsonl"
    with open_fixture_write("TORTURE_LEDGER", path, "a", permissions=0o600) as stream:
        fcntl.flock(stream, fcntl.LOCK_EX)
        stream.write(json.dumps({"at": round(time.time(), 4), **fields}) + "\n")
        stream.flush()


@dataclass
class Work:
    """One thing a conversation was asked, and how far it is."""

    kind: str
    token: str | None
    steps: int = 2
    sleep: float = 0.35
    approve: str | None = None
    done: int = 0
    answered: str | None = None
    send_mail_to: str | None = None
    mail_token: str | None = None
    reply_msg_id: str | None = None
    reply_token: str | None = None
    side_effect_done: bool = False
    cached: bool = False
    exits: bool = False

    def label(self, step):
        return f"step-{step}-{self.token or 'turn'}"

    @property
    def asks(self):
        return self.approve == "bash" and self.answered is None

    def side_effect_command(self, session):
        """Return (event_name, cli_args, command_label) when a mail/reply CLI call is due."""
        if self.side_effect_done:
            return None
        if self.kind == "prompt" and self.send_mail_to and self.mail_token:
            body = f"Relay from {session[:8]} [torture-mail: {self.mail_token}]"
            return (
                "session_mail_sent",
                ["send", self.send_mail_to, body],
                f"cagents send {self.send_mail_to} ...",
            )
        if self.kind == "mail" and self.reply_msg_id and self.reply_token:
            body = f"Reply from {session[:8]} [torture-reply: {self.reply_token}]"
            return (
                "mail_reply_sent",
                ["reply", self.reply_msg_id, body],
                f"cagents reply {self.reply_msg_id} ...",
            )
        return None

    @property
    def reply(self):
        reply = f"Completed {self.kind} {self.token or 'turn'} in {self.steps} steps."
        return reply if self.answered in (None, "allow") else f"{reply} Its last command was refused."


def asked_work(text):
    """What a prompt asks for, in its order. A token named twice counts twice:
    that is a message delivered twice."""
    work = []
    for block in re.split(r"\n\s*\n", text):
        matches = list(ASKED.finditer(block))
        if not matches:
            continue
        for index, match in enumerate(matches):
            kind, token, rest = match.groups()
            if kind == "mail":
                prev_end = matches[index - 1].end() if index > 0 else 0
                next_start = matches[index + 1].start() if index + 1 < len(matches) else len(block)
                segment = block[prev_end:next_start]
                reply_match = REPLY_BACK.search(segment)
                msg_match = REPLY_MSG_ID.search(segment)
                work.append(Work(
                    "mail",
                    token,
                    reply_msg_id=msg_match.group(1) if msg_match else None,
                    reply_token=reply_match.group(1) if reply_match else None,
                ))
                continue
            options = dict(OPTION.findall(rest))
            work.append(Work(
                "prompt",
                token,
                max(1, int(options.get("steps", 2))),
                float(options.get("sleep", 0.35)),
                options.get("approve"),
                send_mail_to=options.get("send-mail-to"),
                mail_token=options.get("mail-token"),
                cached=options.get("cache") == "5m",
                exits=options.get("then") == "exit",
            ))
    return work


def _run_cagents_pumped(args, pump, timeout_sec, *, cancelled=None):
    """Run `cagents --json --no-start ...` while pumping an ACP loop so cancel/EOF never starve."""
    proc = subprocess.Popen(
        ["cagents", "--json", "--no-start", *args],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    out_chunks, err_chunks = [], []

    def _drain(stream, bucket):
        try:
            bucket.append(stream.read())
        finally:
            stream.close()

    t_out = threading.Thread(target=_drain, args=(proc.stdout, out_chunks), daemon=True)
    t_err = threading.Thread(target=_drain, args=(proc.stderr, err_chunks), daemon=True)
    t_out.start()
    t_err.start()
    end = time.monotonic() + timeout_sec
    timed_out = False
    try:
        while proc.poll() is None:
            if cancelled is not None and cancelled():
                proc.kill()
                proc.wait()
                t_out.join(timeout=2.0)
                t_err.join(timeout=2.0)
                return -1, "".join(out_chunks), "cancelled"
            if time.monotonic() >= end:
                timed_out = True
                proc.kill()
                proc.wait()
                break
            pump(min(0.05, max(0.005, end - time.monotonic())))
        t_out.join(timeout=5.0)
        t_err.join(timeout=5.0)
    except BaseException:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        t_out.join(timeout=2.0)
        t_err.join(timeout=2.0)
        raise
    if timed_out:
        return 124, "".join(out_chunks), f"timeout after {timeout_sec}s"
    return proc.returncode, "".join(out_chunks), "".join(err_chunks)


def _run_cagents_no_start_retry(args, *, pump=None, deadline_sec=60.0, cancelled=None):
    """Run a cagents CLI call with --no-start, retrying across daemon restarts."""
    deadline = time.monotonic() + deadline_sec
    last_rc = 1
    last_out = ""
    last_err = ""
    while True:
        if cancelled is not None and cancelled():
            return -1, last_out, "cancelled"
        remaining = max(5.0, min(20.0, deadline - time.monotonic()))
        if pump is None:
            try:
                res = subprocess.run(
                    ["cagents", "--json", "--no-start", *args],
                    stdin=subprocess.DEVNULL,
                    capture_output=True,
                    text=True,
                    timeout=remaining,
                )
                last_rc, last_out, last_err = res.returncode, res.stdout, res.stderr
            except subprocess.TimeoutExpired as exc:
                last_rc, last_out, last_err = 124, "", f"timeout after {exc.timeout}s"
        else:
            last_rc, last_out, last_err = _run_cagents_pumped(
                args, pump, remaining, cancelled=cancelled
            )
        if last_rc == 0:
            return last_rc, last_out, last_err
        if cancelled is not None and cancelled():
            return -1, last_out, "cancelled"
        if time.monotonic() >= deadline:
            return last_rc, last_out, last_err
        combined = f"{last_out} {last_err}".lower()
        if not any(needle in combined for needle in RETRYABLE_CLI_NEEDLES):
            return last_rc, last_out, last_err
        if pump is None:
            time.sleep(0.3)
        else:
            sleep_until = time.monotonic() + 0.3
            while time.monotonic() < sleep_until:
                if cancelled is not None and cancelled():
                    return -1, last_out, "cancelled"
                pump(min(0.05, max(0.005, sleep_until - time.monotonic())))


class Desk:
    """What a provider's conversations have been asked and not yet finished."""

    def __init__(self, root, provider):
        self.root, self.provider = Path(root), provider
        self.lock = threading.RLock()
        # By conversation: the running turn's ID and work, and what earlier
        # processes of the conversation left unfinished.
        self.turns, self.open, self.left = {}, {}, {}

    def path(self, session):
        if not re.fullmatch(r"[A-Za-z0-9._-]+", session):
            raise ValueError(f"a conversation ID names no file: {session!r}")
        return self.root / "provider-work" / f"{self.provider}-{session}.json"

    def record(self, event, session, work, **more):
        append_ledger(self.root, event=event, token=work.token, provider=self.provider,
                      session=session, turn=self.turns.get(session), pid=os.getpid(), **more)

    def begin(self, session, turn, text):
        """A prompt started `turn`. A message to carry on also takes up what
        was left, unless it brings the same request again."""
        with self.lock:
            if session not in self.left:
                self.left[session] = self._load(session)
            self.turns[session] = turn
            asked = asked_work(text)
            resumed = []
            if CARRY_ON.search(text):
                again = {(work.kind, work.token) for work in asked}
                resumed = [work for work in self.left[session] if (work.kind, work.token) not in again]
                self.left[session] = []
            if not asked and not resumed:
                asked = [Work("other", None, steps=0 if CARRY_ON.search(text) else 2)]
            self.open[session] = resumed + asked
            self._save(session)
            for work in resumed:
                self.record(f"{work.kind}_resumed", session, work, step=work.done, prompt=text[:240])
            self._received(session, asked, text)

    def join(self, session, text):
        """A message was read into the running turn."""
        with self.lock:
            asked = asked_work(text) or [Work("other", None)]
            self.open[session].extend(asked)
            self._save(session)
            self._received(session, asked, text)

    def _received(self, session, asked, text):
        for work in asked:
            self.record(STARTED[work.kind], session, work, ppid=os.getppid(),
                        has_auth="CAGENTS_AGENT_AUTHORITY" in os.environ, prompt=text[:240])

    def next(self, session):
        with self.lock:
            return next(iter(self.open.get(session, ())), None)

    def stepped(self, session, work):
        with self.lock:
            work.done += 1
            self._save(session)

    def side_effect_completed(self, session, work, rc, stderr_s):
        """Persist side_effect_done and log the matching session_mail_sent / mail_reply_sent row."""
        with self.lock:
            work.side_effect_done = True
            self._save(session)
            err = (stderr_s or "").strip()[:200]
            if work.kind == "prompt" and work.send_mail_to and work.mail_token:
                append_ledger(
                    self.root,
                    event="session_mail_sent",
                    token=work.mail_token,
                    source_token=work.token,
                    target=work.send_mail_to,
                    provider=self.provider,
                    session=session,
                    turn=self.turns.get(session),
                    pid=os.getpid(),
                    returncode=rc,
                    stderr=err,
                )
            elif work.kind == "mail" and work.reply_msg_id and work.reply_token:
                append_ledger(
                    self.root,
                    event="mail_reply_sent",
                    token=work.reply_token,
                    source_token=work.token,
                    reply_to=work.reply_msg_id,
                    provider=self.provider,
                    session=session,
                    turn=self.turns.get(session),
                    pid=os.getpid(),
                    returncode=rc,
                    stderr=err,
                )

    def asking(self, session, work, request):
        self.record("approval_asked", session, work, request_id=request, approval_kind=work.approve)

    def answered(self, session, work, request, behavior, decision):
        with self.lock:
            work.answered = behavior
            self._save(session)
            self.record("approval_answered", session, work, request_id=request,
                        approval_kind=work.approve, behavior=behavior, decision=decision)

    def finished(self, session, work):
        with self.lock:
            if work not in self.open.get(session, ()):
                return
            self.open[session].remove(work)
            self._save(session)
            self.record(f"{work.kind}_done", session, work)

    def stopped(self, session):
        """The client stopped the turn, so its work is dropped."""
        self._close(session, "stopped", [])

    def cut(self, session):
        """The turn ended with this process, and its work is left."""
        self._close(session, "cut", self.open.get(session, []))

    def _close(self, session, how, left):
        with self.lock:
            unfinished = self.open.pop(session, [])
            self.left[session] = self.left.get(session, []) + left
            self._save(session)
            for work in unfinished:
                self.record(f"{work.kind}_{how}", session, work, step=work.done)

    def _load(self, session):
        try:
            saved = json.loads(require_fixture_home("provider work", self.path(session)).read_text())
        except FileNotFoundError:
            return []
        return [Work(**work) for work in saved]

    def _save(self, session):
        work = self.left.get(session, []) + self.open.get(session, [])
        if not work:
            unlink_fixture_file("provider work", self.path(session))
            return
        with atomic_fixture_write("provider work", self.path(session)) as stream:
            json.dump([asdict(item) for item in work], stream)


class TurnEnded(Exception):
    """The turn a thread was playing has been stopped or cut."""


def prompt_text(blocks):
    return "\n".join(block.get("text", "") for block in blocks or [] if block.get("type") == "text")


def load_peer(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


# --- Codex -----------------------------------------------------------------


class Rollout:
    """What Codex saves of a thread while its turns run. The service reads
    here whether a turn it lost sight of was completed: the prompt is found
    by the ID its sender gave it, and the turn's end holds its last message."""

    def __init__(self, peer):
        self.peer, self.unfinished = peer, set()
        finished = peer.append_turn

        # The peer saves a whole turn at its end, without either of those.
        def append_turn(codex_home, thread, turn, prompt):
            if turn["id"] not in self.unfinished:
                return finished(codex_home, thread, turn, prompt)
            self.unfinished.remove(turn["id"])
            if turn["status"] == "interrupted":
                end = {"type": "turn_aborted", "reason": "interrupted"}
            else:
                said = [item["text"] for item in turn["items"] if item["type"] == "agentMessage"]
                end = {"type": "task_complete", "last_agent_message": said[-1] if said else None}
            self.event(codex_home, thread, turn["id"], **end)

        peer.append_turn = append_turn

    def write(self, home, thread, kind, payload):
        path = self.peer.rollout(home, thread)
        if path is None:
            return
        stamp = time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime())
        with open_fixture_write("CODEX_HOME", path, "a") as rollout:
            rollout.write(json.dumps({"timestamp": stamp, "type": kind, "payload": payload}) + "\n")

    def event(self, home, thread, turn, **event):
        self.write(home, thread, "event_msg", {**event, "turn_id": turn})

    def message(self, home, thread, role, text):
        kind = "input_text" if role == "user" else "output_text"
        self.write(home, thread, "response_item", {
            "type": "message", "role": role, "content": [{"type": kind, "text": text}]})

    def started(self, home, thread, turn):
        self.unfinished.add(turn)
        self.event(home, thread, turn, type="task_started")

    def asked(self, home, thread, turn, item):
        text = prompt_text(item["content"])
        self.message(home, thread, "user", text)
        self.event(home, thread, turn, type="item_completed", item={
            "type": "UserMessage", "id": item["id"], "client_id": item.get("clientId"),
            "content": [{"type": "Text", "text": text}]})

    def completed(self, home, thread, turn, item):
        if item["type"] == "agentMessage":
            self.message(home, thread, "assistant", item["text"])
        elif (recorded := self.peer.rollout_item(item, item.get("cwd"))) is not None:
            self.event(home, thread, turn, type="item_completed", item=recorded)


def codex_scenario(base, review, desk, cwd, rollout):
    """`base` with its turns replaced by the desk's work.

    The peer already goes on without a client: a frame it plays reaches every
    connected client and the history the next one reads. A turn here is played
    by the thread of the connection that started it, which outlives it."""

    class Scenario(base):
        def __init__(self):
            super().__init__()
            self.name = None
            self.cwd = cwd
            self.broadcast = None
            # The permission the turn waits on, as it was requested, with its
            # work and what the client answered.
            self.question = self.question_work = self.decision = None

        def restore(self, state):
            """A turn found running in saved state ended with its process."""
            state = copy.deepcopy(state)
            latest = state.get("latest")
            if latest and latest["status"] == "inProgress":
                latest["status"] = "interrupted"
                for item in latest["items"]:
                    if item.get("status") == "inProgress":
                        item["status"] = "failed"
            state["interrupting"] = []
            super().restore(state)

        def _request(self, frame, codex_home):
            method, identifier = frame.get("method"), frame.get("id")
            params = frame.get("params") or {}
            if method is None and self.question and identifier == self.question["id"]:
                return self._decided(frame, codex_home)
            if method == "turn/start" and not prompt_text(params.get("input")).startswith("/"):
                return self._begun(identifier, params, codex_home)
            responses = super()._request(frame, codex_home)
            if not responses or "error" in responses[0]:
                return responses
            if method in ("thread/start", "thread/resume"):
                self.cwd = params.get("cwd") or self.cwd
            if params.get("threadId") == self.thread:
                if method == "turn/steer":
                    desk.join(self.thread, prompt_text(params.get("input")))
                    rollout.asked(self.home, self.thread, self.latest["id"], {
                        "id": str(uuid.uuid4()), **review.peer.user_message(params)})
                elif method == "turn/interrupt":
                    self.question = None
                    desk.stopped(self.thread)
                elif method == "thread/resume" and self.question:
                    # Codex asks a client that resumes the thread again.
                    responses.append(self.question)
            if method == "thread/list" and self.child_latest is None:
                # The peer's subagent, which no turn here starts.
                responses[0]["result"]["data"] = []
            return responses

        def _begun(self, identifier, params, codex_home):
            def refused(message):
                return [{"id": identifier, "error": {"code": -32602, "message": message}}]
            if params.get("threadId") != self.thread:
                return refused("Prompt the fixture thread")
            if self.latest and self.latest["status"] == "inProgress":
                return refused("Fixture turn is still active")
            self.home = codex_home
            self.loaded.add(self.thread)
            self.model = params.get("model") or self.model
            self.reasoning = params.get("effort", self.reasoning)
            self.cwd = params.get("cwd") or self.cwd
            text, turn = prompt_text(params.get("input")), str(uuid.uuid4())
            started = {"id": turn, "status": "inProgress", "items": []}
            self.prompts[turn] = text
            self._set_latest(started)
            self._advance(self.thread)
            asked = {"id": f"{turn}-user", **review.peer.user_message(params)}
            rollout.started(codex_home, self.thread, turn)
            self._record_settings(codex_home, turn)
            rollout.asked(codex_home, self.thread, turn, asked)
            desk.begin(self.thread, turn, text)
            return [{"id": identifier, "result": {"turn": started}},
                    self._notify("turn/started", turn=started),
                    self._notify("item/completed", turnId=turn, item=asked),
                    # Has the peer play the rest on a thread of its own.
                    {"_sleep": 0, "_turn": turn}]

        def play(self, responses, publish, request_lock, generations):
            turn = responses[-1].get("_turn") if responses else None
            if turn is None:
                return super().play(responses, publish, request_lock, generations)
            super().play(responses[:-1], publish, request_lock, generations)
            Turn(self, turn, self.broadcast or publish, request_lock, generations).run()

        def _decided(self, frame, codex_home):
            decision = (frame.get("result") or {}).get("decision")
            allowed = decision in ("accept", "acceptForSession") or review.allows(decision)
            behavior = "allow" if allowed else "cancelled" if decision == "cancel" else "deny"
            request, self.question, self.approval = self.question["id"], None, None
            desk.answered(self.thread, self.question_work, request, behavior, decision)
            self.decision = behavior
            self._changed.notify_all()
            resolved = [self._notify("serverRequest/resolved", requestId=request)]
            if behavior != "cancelled":
                return resolved
            # Codex's cancel refuses the command and stops its turn.
            return resolved + self._request({"id": request, "method": "turn/interrupt", "params": {
                "threadId": self.thread, "turnId": self.latest["id"]}}, codex_home)[1:]

    class Turn:
        """One turn's work, played as Codex plays it: whoever is connected."""

        def __init__(self, scenario, turn, publish, request_lock, generations):
            self.scenario, self.turn, self.publish = scenario, turn, publish
            self.request_lock, self.generations = request_lock, generations
            self.exits = False

        def send(self, method, **params):
            """Sends a frame and enters it in history, unless the turn ended.
            The caller holds the request lock, so that no Stop comes between."""
            frame = self.scenario._notify(method, **params)
            if not self.scenario.observe(frame, self.generations):
                raise TurnEnded
            self.publish(frame)

        def item(self, method, item):
            self.send(method, turnId=self.turn, item=item)
            if method == "item/completed":
                rollout.completed(self.scenario.home, self.scenario.thread, self.turn, item)

        def run(self):
            try:
                while (work := self.next()) is not None:
                    self.perform(work)
                    self.exits |= work.exits
            except TurnEnded:
                return
            if self.exits:
                time.sleep(0.5)  # until its clients have read the turn's end
                os._exit(0)

        def next(self):
            """The turn's next work, or None once it has completed: a message
            steered into it is either read or refused."""
            scenario = self.scenario
            with self.request_lock:
                work = desk.next(scenario.thread)
                if work is None:
                    with scenario._changed:
                        items = copy.deepcopy(scenario.latest["items"])
                    self.send("turn/completed",
                              turn={"id": self.turn, "status": "completed", "items": items})
                    self.send("thread/status/changed", status={"type": "idle"})
                return work

        def command(self, name, line):
            return {"id": f"{name}-{uuid.uuid4()}", "type": "commandExecution", "command": line,
                    "cwd": self.scenario.cwd, "status": "inProgress", "aggregatedOutput": ""}

        def perform(self, work):
            scenario = self.scenario
            if (effect := work.side_effect_command(scenario.thread)) is not None:
                _, cli_args, label = effect
                item = self.command("cagents-mail", label)
                with self.request_lock:
                    self.item("item/started", item)
                # Execute outside request_lock so daemon reconnection across SIGKILL is never blocked.
                rc, stdout_s, stderr_s = _run_cagents_no_start_retry(cli_args)
                desk.side_effect_completed(scenario.thread, work, rc, stderr_s)
                output = (stdout_s.strip() or stderr_s.strip() or "ok")[:300]
                settled = (
                    {"status": "completed", "exitCode": 0, "aggregatedOutput": output + "\n"}
                    if rc == 0
                    else {"status": "failed", "exitCode": rc, "aggregatedOutput": output + "\n"}
                )
                with self.request_lock:
                    self.item("item/completed", {**item, **settled})
            while work.done < work.steps:
                label = work.label(work.done + 1)
                item = self.command(label, f"echo {label}")
                with self.request_lock:
                    self.item("item/started", item)
                if not scenario._pause(work.sleep, self.generations):
                    raise TurnEnded
                with self.request_lock:
                    self.item("item/completed", {**item, "status": "completed", "exitCode": 0,
                                                 "aggregatedOutput": label + "\n"})
                    desk.stepped(scenario.thread, work)
            if work.asks:
                self.ask(work)
            with self.request_lock:
                if work.cached:
                    used = {"inputTokens": 4200, "cachedInputTokens": 0, "outputTokens": 20, "totalTokens": 4220}
                    self.send("thread/tokenUsage/updated", turnId=self.turn,
                              tokenUsage={"total": used, "last": used, "modelContextWindow": 200000})
                    # Codex isn't stopped before it said that no goal goes on. Asked for only then, it takes the
                    # service five minutes more.
                    self.send("thread/goal/cleared")
                self.item("item/completed", {"id": f"answer-{uuid.uuid4()}", "type": "agentMessage",
                                             "text": work.reply, "phase": None})
                desk.finished(scenario.thread, work)

        def ask(self, work):
            scenario = self.scenario
            line = f"echo approved-{work.token}"
            item = self.command("approval", line)
            request = f"approval-{uuid.uuid4()}"
            with self.request_lock:
                self.item("item/started", item)
                desk.asking(scenario.thread, work, request)
                scenario.question_work, scenario.decision = work, None
                # The peer withdraws what it keeps here when the turn is stopped.
                scenario.approval = (request, self.turn, item, "", "")
                scenario.question = {
                    "id": request, "method": "item/commandExecution/requestApproval",
                    "params": {"threadId": scenario.thread, "turnId": self.turn, "itemId": item["id"],
                               "command": line, "cwd": item["cwd"],
                               "reason": f"Run torture command for {work.token}"}}
                self.publish(scenario.question)
            with scenario._changed:
                while scenario.decision is None:
                    if scenario._generations.get(scenario.thread) != self.generations.get(scenario.thread):
                        raise TurnEnded
                    scenario._changed.wait()
                allowed = scenario.decision == "allow"
            settled = ({"status": "completed", "exitCode": 0, "aggregatedOutput": f"approved-{work.token}\n"}
                       if allowed else {"status": "declined"})
            with self.request_lock:
                self.item("item/completed", {**item, **settled})

    return Scenario


def run_codex(root, peers):
    module = load_peer("counting_codex_peer", peers / "rehearsal-codex.py")
    answering_peer = module.answering_peer

    def counting_peer(review):
        peer = answering_peer(review)

        def serve(connection, home, scenario, request_lock, notifications=None):
            if notifications is not None:
                scenario.broadcast = notifications.publish
            peer.serve(connection, home, scenario, request_lock, notifications)

        scenario = codex_scenario(peer.Scenario, review, Desk(root, "codex"),
                                  str(root / "home/proj"), Rollout(review.peer))
        return types.SimpleNamespace(Scenario=scenario, serve=serve)

    module.answering_peer = counting_peer
    module.main()


# --- Antigravity and Muse --------------------------------------------------


def acp_agent(module, desk):
    """`module.Agent` with its turns replaced by the desk's work.

    One thread reads and works, as in the peer: whatever arrives meanwhile is
    handled while a step waits, and the input's end raises out of the turn."""
    agy = module.SHAPE == "agy"
    # The ID of each conversation's running turn, in Muse's log.
    runs = {}

    def agy_log(session, source, kind, **step):
        """Adds a step to the log Antigravity keeps of the conversation."""
        path = module.AGY_DATA / "brain" / session.id / ".system_generated/logs/transcript_full.jsonl"
        with open_fixture_write("session log", path, "a+") as log:
            log.seek(0)
            log.write(json.dumps({
                "step_index": sum(1 for _ in log), "source": source, "type": kind, "status": "DONE",
                "created_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), **step}) + "\n")

    def muse_log(session, kind, **event):
        """Adds an event of the running turn to the log Muse keeps."""
        session.log_muse("runtime.session", {
            "kind": "run", "run_id": runs[session.id], "event": {"kind": kind, **event}})

    def log_prompt(session, text):
        if agy:
            agy_log(session, "USER_EXPLICIT", "USER_INPUT",
                    content=f"<USER_REQUEST>\n{text}\n</USER_REQUEST>")
        else:
            runs[session.id] = str(uuid.uuid4())
            muse_log(session, "started", prompt=text)

    def log_command(session, call, output):
        """A command that finished: a reader of the log finds each step once,
        also where a turn was cut during one and took it up again."""
        if agy:
            agy_log(session, "MODEL", "PLANNER_RESPONSE",
                    tool_calls=[{"name": "run_command", "args": call["rawInput"]}])
        else:
            muse_log(session, "assistant_tool_calls_committed", tool_calls=[
                {"call_id": call["toolCallId"], "name": "bash", "args": call["rawInput"]}])
            muse_log(session, "tool_result_batch_committed", results=[
                {"tool_call_id": call["toolCallId"], "text": json.dumps(
                    {"command": call["title"], "exit_code": 0, "output": output})}])

    def log_message(session, text):
        if agy:
            agy_log(session, "MODEL", "PLANNER_RESPONSE", content=text)
        else:
            muse_log(session, "assistant_message_committed", message_id=str(uuid.uuid4()),
                     phase="final", text=text)

    class Agent(module.Agent):
        def turn(self, session, params):
            blocks = params.get("prompt") or []
            text = prompt_text(blocks)
            if text.startswith("/"):
                return super().turn(session, params)
            with self.cuts(session):
                desk.begin(session.id, self.owed[session.id], text)
                for block in blocks:
                    session.update({"sessionUpdate": "user_message_chunk", "content": block})
                if session.title is None:
                    session.title = next(iter(text.strip().splitlines()), "")[:60] or None
                log_prompt(session, text)
                self.remember(session)
                stop = "end_turn"
                while stop == "end_turn" and (work := self.next(session)) is not None:
                    stop = self.perform(session, work)
                if stop == "cancelled":
                    desk.stopped(session.id)
                self.usage(session)
                result = {"stopReason": stop}
                if agy:
                    result["usage"] = module.USAGE
                module.reply(self.owed[session.id], result)

        @contextmanager
        def cuts(self, session):
            try:
                yield
            except (SystemExit, BrokenPipeError):
                desk.cut(session.id)
                raise

        def next(self, session):
            """The turn's next work, once it has read what was sent into it."""
            for text, blocks in self.steered.pop(session.id, []):
                for block in blocks:
                    session.update({"sessionUpdate": "user_message_chunk", "content": block}, live=False)
                desk.turns[session.id] = self.owed[session.id]
                desk.join(session.id, text)
                log_prompt(session, text)
            return desk.next(session.id)

        def command(self, session, line):
            """A shell command's fields, as each of the two reports one."""
            arguments = ({"CommandLine": line, "Cwd": session.cwd} if agy
                         else {"command": line, "cwd": session.cwd})
            return {"toolCallId": f"call-{uuid.uuid4()}", "title": line, "kind": "execute",
                    "rawInput": arguments, **({"name": "run_command"} if agy else {})}

        def output(self, text):
            if agy:
                return {"status": "completed", "rawOutput": {"output": text, "exit_code": 0}}
            return {"status": "completed", "rawOutput": {"exitCode": 0},
                    "content": [{"type": "content", "content": {"type": "text", "text": text}}]}

        def perform(self, session, work):
            if (effect := work.side_effect_command(session.id)) is not None:
                _, cli_args, label = effect
                call = self.command(session, label)
                session.update({"sessionUpdate": "tool_call", **call, "status": "in_progress"})
                settle = {"sessionUpdate": "tool_call_update", "toolCallId": call["toolCallId"]}
                rc, stdout_s, stderr_s = _run_cagents_no_start_retry(
                    cli_args,
                    pump=self.pump,
                    cancelled=lambda: session.id in self.cancelled,
                )
                if rc == -1 and session.id in self.cancelled:
                    session.update({**settle, "status": "failed"})
                    return "cancelled"
                desk.side_effect_completed(session.id, work, rc, stderr_s)
                output = (stdout_s.strip() or stderr_s.strip() or "ok")[:300]
                if rc == 0:
                    session.update({**settle, **self.output(output + "\n")})
                    log_command(session, call, output + "\n")
                else:
                    session.update({
                        **settle,
                        "status": "failed",
                        "rawOutput": {"output": output, "exit_code": rc},
                    })
            while work.done < work.steps:
                label = work.label(work.done + 1)
                call = self.command(session, f"echo {label}")
                session.update({"sessionUpdate": "tool_call", **call, "status": "in_progress"})
                settle = {"sessionUpdate": "tool_call_update", "toolCallId": call["toolCallId"]}
                if self.pause(work.sleep, session):
                    session.update({**settle, "status": "failed"})
                    return "cancelled"
                session.update({**settle, **self.output(label + "\n")})
                desk.stepped(session.id, work)
                log_command(session, call, label + "\n")
            if work.asks and self.ask(session, work) == "cancelled":
                return "cancelled"
            self.say(session, work.reply)
            log_message(session, work.reply)
            self.usage(session)
            desk.finished(session.id, work)
            return "end_turn"

        def ask(self, session, work):
            call = self.command(session, f"echo approved-{work.token}")
            session.update({"sessionUpdate": "tool_call", **call, "status": "pending"})
            options = ([("allow", "Allow", "allow_once"), ("deny", "Deny", "reject_once")] if agy
                       else [("proceed_once", "Allow", "allow_once"),
                             ("proceed_always", "Always allow", "allow_always"),
                             ("cancel", "Reject", "reject_once")])
            request = f"agent-{self.next_request + 1}"
            desk.asking(session.id, work, request)
            self.call("session/request_permission", {
                "sessionId": session.id, "toolCall": {**call, "status": "pending"},
                "options": [dict(zip(("optionId", "name", "kind"), option)) for option in options]})
            while request not in self.responses and session.id not in self.cancelled:
                self.pump(0.1)
            answer = self.responses.pop(request, None) or {}
            outcome = (answer.get("result") or {}).get("outcome") or {}
            settle = {"sessionUpdate": "tool_call_update", "toolCallId": call["toolCallId"]}
            if outcome.get("outcome") != "selected":
                desk.answered(session.id, work, request, "cancelled", outcome or None)
                session.update({**settle, "status": "failed"})
                return "cancelled"
            allowed = outcome.get("optionId") in ("allow", "proceed_once", "proceed_always")
            desk.answered(session.id, work, request, "allow" if allowed else "deny", outcome["optionId"])
            if allowed:
                log_command(session, call, f"approved-{work.token}\n")
            session.update({**settle, **(self.output(f"approved-{work.token}\n") if allowed else {
                "status": "failed", "rawOutput": {"output": "Refused by the user"}})})
            return "allow" if allowed else "deny"

    return Agent


def load_acp_peer(path):
    """The ACP peer's module and what its script does last. Everything it does
    to start is in its `__main__` block, which no import runs."""
    *definitions, start = ast.parse(path.read_text(), str(path)).body
    if not isinstance(start, ast.If) or "__main__" not in ast.unparse(start.test):
        raise ValueError(f"{path.name} no longer ends in its __main__ block")
    module = types.ModuleType("counting_acp_peer")
    module.__file__ = str(path)
    run = lambda body: exec(compile(ast.Module(body, type_ignores=[]), str(path), "exec"), module.__dict__)
    run(definitions)
    return module, lambda: run(start.body)


def run_acp(root, peers):
    # Both lock a conversation while they have it open, and keep its log.
    os.environ["FAKE_ACP_PRESENCE"] = "1"
    module, start = load_acp_peer(peers / "fake-acp-agent.py")
    module.Agent = acp_agent(module, Desk(root, module.SHAPE))
    start()


# --- Oh My Pi --------------------------------------------------------------


def omp_peer(module, desk):
    """`module.Peer` with its turns replaced by the desk's work, and an empty
    conversation kept in a session file in place of its two failed workers."""

    class Peer(module.Peer):
        def __init__(self, session, *arguments):
            super().__init__(session, *arguments)
            self.modern = True
            self.history = []
            self.woken = threading.Condition(self.output)
            # The running turn's messages, and the command it is waiting on.
            self.turn = self.running = None
            self.steering, self.follow_ups = [], []
            # The daemon finds it by the ID after the time it began.
            self.session_file = (self.home / ".omp/agent/sessions/fixture"
                                 / f"2026-01-01T00-00-00-000Z_{session}.jsonl")
            self.entry = None
            self.reopen()

        # The session file, as Oh My Pi's: one entry per message.

        def reopen(self):
            path = require_fixture_home("HOME", self.session_file)
            if not path.exists():
                return
            for line in path.read_text().splitlines():
                saved = json.loads(line)
                if saved["type"] == "message":
                    self.history.append(saved["message"])
                    self.entry = saved["id"]
                    self.clock = saved["message"]["timestamp"]

        def keep(self, item):
            entry = {"type": "message", "id": uuid.uuid4().hex[:8], "parentId": self.entry,
                     "timestamp": module.written(item["timestamp"]), "message": item}
            lines = [entry]
            if not self.session_file.exists():
                lines.insert(0, {"type": "session", "id": self.session, "cwd": os.getcwd()})
            with open_fixture_write("HOME", self.session_file, "a", permissions=0o600) as stream:
                stream.write("".join(json.dumps(line) + "\n" for line in lines))
            self.entry = entry["id"]

        def deliver(self, item):
            self.clock = max(self.clock, int(time.time() * 1000) - 1)
            super().deliver(item)
            self.keep(item)
            return item

        def state(self):
            state = super().state()
            state.update(sessionName=None, queuedMessageCount=len(self.steering) + len(self.follow_ups))
            if not self.session_file.exists():
                state.pop("sessionFile")
            return state

        def handle(self, request):
            kind = request.get("type")
            with self.output:
                if kind in ("steer", "follow_up"):
                    self.answer(request)
                    if self.turn is None:
                        self.begin(str(request.get("message", "")), None)
                    else:
                        (self.steering if kind == "steer" else self.follow_ups).append(
                            str(request.get("message", "")))
                elif kind == "abort_and_restore_queue":
                    queued = [[{"text": text} for text in queue]
                              for queue in (self.steering, self.follow_ups)]
                    self.abort(request, {"steering": queued[0], "followUp": queued[1]})
                elif kind == "get_subagents":
                    self.answer(request, {"subagents": []})
                else:
                    super().handle(request)

        def prompt(self, request):
            text = str(request.get("message", ""))
            if text.startswith("/"):
                super().prompt(request)
            elif self.turn is not None:
                self.answer(request, error="A fixture turn is already active.")
            else:
                self.answer(request)
                self.begin(text, request.get("id"))

        def begin(self, text, prompt):
            self.prompt_id = prompt
            desk.begin(self.session, prompt, text)
            self.send({"type": "agent_start"})
            user = self.deliver(module.message("user", 0, text))
            self.held_turn, self.turn = user, [user]
            threading.Thread(target=self.play, args=(self.turn,), daemon=True).start()

        def play(self, turn):
            try:
                while (work := self.next(turn)) is not None:
                    self.perform(turn, work)
            except TurnEnded:
                pass
            except BrokenPipeError:
                self.cut()

        @contextmanager
        def during(self, turn):
            """Holds the conversation for one step of `turn`, if it still runs."""
            with self.output:
                if self.turn is not turn:
                    raise TurnEnded
                yield

        def next(self, turn):
            """The turn's next work, once it has read what was sent into it;
            None once it has ended. Oh My Pi reads a follow-up only when it
            has nothing else to do."""
            with self.during(turn):
                self.read(turn, self.steering)
                if desk.next(self.session) is None:
                    self.read(turn, self.follow_ups)
                work = desk.next(self.session)
                if work is None:
                    self.settle("completed")
                return work

        def read(self, turn, queue):
            while queue:
                text = queue.pop(0)
                desk.join(self.session, text)
                turn.append(self.deliver(module.message("user", 0, text)))

        def settle(self, status):
            turn, self.turn, self.held_turn = self.turn, None, None
            self.send({"type": "agent_end", "isTerminal": True, "messages": turn})
            prompt, self.prompt_id = self.prompt_id, None
            if prompt is not None:
                self.send({"type": "prompt_result", "id": prompt, "status": status,
                           "agentInvoked": True, "sessionSettled": True})

        def perform(self, turn, work):
            while work.done < work.steps:
                label = work.label(work.done + 1)
                call = {"toolCallId": f"call-{uuid.uuid4()}", "toolName": "bash"}
                arguments = {"command": f"echo {label}"}
                with self.during(turn):
                    self.running = call
                    asked = module.message("assistant", 0, "")
                    asked.update(stopReason="toolUse", content=[{
                        "type": "toolCall", "id": call["toolCallId"], "name": "bash",
                        "arguments": arguments}])
                    turn.append(self.deliver(asked))
                    self.send({"type": "tool_execution_start", **call, "args": arguments})
                    self.woken.wait_for(lambda: self.turn is not turn, work.sleep)
                with self.during(turn):
                    self.returned(turn, call, label + "\n")
                    desk.stepped(self.session, work)
            with self.during(turn):
                if work.asks:
                    # The peer shows no request of Oh My Pi's for a permission.
                    desk.record("approval_skipped", self.session, work, approval_kind=work.approve)
                turn.append(self.deliver(module.message("assistant", 0, work.reply)))
                desk.finished(self.session, work)

        def returned(self, turn, call, text, failed=False):
            self.running = None
            result = {"content": [{"type": "text", "text": text}], "details": {}}
            self.send({"type": "tool_execution_end", **call, "result": result, "isError": failed})
            turn.append(self.deliver({"role": "toolResult", **call, "isError": failed, **result}))

        def abort(self, request, data=None):
            self.answer(request, data)
            self.steering.clear()
            self.follow_ups.clear()
            if self.turn is None:
                return
            desk.stopped(self.session)
            turn = self.turn
            if self.running:
                self.returned(turn, self.running, "Command aborted", failed=True)
            reply = module.message("assistant", 0, "The fixture turn was interrupted.")
            reply["stopReason"] = "aborted"
            turn.append(self.deliver(reply))
            self.settle("aborted")
            self.woken.notify_all()

        def cut(self):
            with self.output:
                if self.turn is not None:
                    self.turn = None
                    desk.cut(self.session)
                    self.woken.notify_all()

    return Peer


def run_omp(root, peers):
    module = load_peer("counting_omp_peer", peers / "omp-child-errors.py")
    opened = []
    counting = omp_peer(module, Desk(root, "omp"))

    def open_peer(*arguments):
        opened.append(counting(*arguments))
        return opened[-1]

    module.Peer = open_peer
    try:
        module.main(sys.argv[1:])
    except BrokenPipeError:
        pass
    finally:
        for peer in opened:
            peer.cut()


# --- Installation ----------------------------------------------------------

# For each provider: where its launcher expects the peer, the files the peer
# itself needs beside it, and what of this module runs it.
KINDS = {
    "codex": ("libexec/codex/rehearsal-codex.py", run_codex, (
        "rehearsal-codex.py", "codex-permission-review.py", "codex-tool-rows.py",
        "terminal-escape-codex.py")),
    "acp": ("libexec/acp/fake-acp-agent.py", run_acp, ("fake-acp-agent.py",)),
    "omp": ("libexec/omp/omp-child-errors.py", run_omp, ("omp-child-errors.py",)),
}
LAUNCHERS = {
    "codex": ("codex", "rehearsal-codex.sh", "codex"),
    "agy": ("acp", "fixture-acp.sh", "agy"),
    "muse": ("acp", "fixture-acp.sh", "muse-upstream"),
    "omp": ("omp", "fixture-omp.sh", "omp"),
}
STUB = '''#!{interpreter}
"""Runs the counting peer; see prove_update_providers.py in ROOT/scripts."""
import sys
from pathlib import Path

sys.dont_write_bytecode = True
HERE = Path(__file__).resolve()
sys.path.insert(0, str(HERE.parents[2] / "scripts"))
from prove_update_providers import {run}

{run}(HERE.parents[2], HERE.parent / "peer")
'''
# What a home holds once its provider is signed in, and the switches that have
# the Codex peer keep producing without a client, echo prompts, and keep every
# turn, as Codex does.
STATE = {
    "codex": {"codex-fixture.json": '{"retained": true}\n', "home/.codex/fixture-user-items": "",
              "home/.codex/fixture-rollouts": "", "home/.codex/fixture-thread-history": "",
              "home/.codex/fixture-goals": ""},
    "agy": {"home/.gemini/antigravity-cli/antigravity-oauth-token": "{}\n"},
    "muse": {"config/muse/auth.json": "{}\n",
             "bin/muse": '#!/bin/sh\nexec muse-upstream "$@"\n'},
    "omp": {},
}
DIRECTORIES = {"codex": (), "agy": ("acp/agy",), "muse": ("acp/muse",), "omp": ()}


def install(root, tests, scripts, providers):
    """Puts the named providers' counting stand-ins into the private `root`.

    `tests` and `scripts` are the repository's directories of those names. The
    root is laid out as torture-restart's `setup()` leaves it. Installing again
    replaces the programs and leaves conversations alone."""
    unknown = sorted(set(providers) - set(PROVIDERS))
    if unknown:
        raise ValueError(f"no counting stand-in for {', '.join(unknown)}")
    if not (Path(root) / FIXTURE_ROOT_MARKER).is_file():
        # A marked ancestor would satisfy the guards, but isn't this root.
        raise ValueError(f"{root} is not a marked fixture root")
    root = require_fixture_home("fixture root", root)
    fixtures, scripts = Path(tests) / "fixtures", Path(scripts)

    def put(relative, content, mode=0o600):
        with atomic_fixture_write("counting provider", root / relative, "wb") as stream:
            stream.write(content if isinstance(content, bytes) else content.encode())
            os.fchmod(stream.fileno(), mode)

    def directory(relative):
        require_fixture_home("counting provider", root / relative).mkdir(
            mode=0o700, parents=True, exist_ok=True)

    if not providers:
        return
    for name in ("fixture_home.py", "prove_update_providers.py"):
        put(f"scripts/{name}", (scripts / name).read_bytes())
    put("bin/lib/fixture-home.sh", (fixtures / "lib/fixture-home.sh").read_bytes(), 0o644)
    for relative in ("logs", "provider-work"):
        directory(relative)
    for provider in providers:
        kind, launcher, program = LAUNCHERS[provider]
        entry, run, peers = KINDS[kind]
        for name in peers:
            put(f"libexec/{kind}/peer/{name}", (fixtures / name).read_bytes())
        put(entry, STUB.format(interpreter=os.path.realpath(sys.executable), run=run.__name__))
        for relative in DIRECTORIES[provider]:
            directory(relative)
        for relative, content in STATE[provider].items():
            put(relative, content, 0o755 if relative.startswith("bin/") else 0o600)
        # Last, so that a program on PATH always finds what it runs.
        put(f"bin/{program}", (fixtures / launcher).read_bytes(), 0o755)
