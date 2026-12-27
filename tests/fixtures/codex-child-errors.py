#!/usr/bin/python3
"""Offline Codex child-error peer using the existing fixture WebSocket framing.

Use a private CAGENTS_CHILD_ERROR_FIXTURE_ROOT, CODEX_HOME beneath that root,
and a private XDG_RUNTIME_DIR. Launch through the ordinary native development
runner with this script as the isolated Codex executable. Default prompts emit
false/null/missing-retry child diagnostics before an authentic failed turn;
`failed-turn`, `retry`, `retry-failed`, `disconnect` and `closed-after-finish`
select the neighboring cases. `pending-approval` leaves a child waiting on
its command approval. `delete-with-pending-approval` removes a child
while its approval is pending. `delete-with-late-approval` also delivers an
approval for that child after deletion. `request-limit` leaves more parent
approvals pending than the adapter's 128-request table holds. `large` adds a multi-page UTF-8 original; `unavailable`
exceeds the per-original quota. Each prompt Codex takes is reported as the
userMessage item its turn starts with. This models protocol/UI behavior only, not
provider execution or account recovery.
One fixture process owns one synthetic parent conversation.
"""

import sys
from pathlib import Path

sys.dont_write_bytecode = True
for _fixture_parent in Path(__file__).resolve().parents:
    if (_fixture_parent / "scripts/fixture_home.py").is_file():
        sys.path.insert(0, str(_fixture_parent / "scripts"))
        break
from fixture_home import require_fixture_home

import importlib.util
import json
import os
import socket
import threading
import uuid

sys.dont_write_bytecode = True
_source = Path(__file__).with_name("terminal-escape-codex.py")
_spec = importlib.util.spec_from_file_location("codex_fixture_transport", _source)
transport = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(transport)


def user_message(params, turn):
    """A prompt as Codex records it: under the ID its sender gave it, if any."""
    message = {"id": f"{turn}-user", "type": "userMessage", "content": params.get("input", [])}
    if "clientUserMessageId" in params:
        message["clientId"] = params["clientUserMessageId"]
    return message


class Scenario:
    def __init__(self):
        self.parent, self.child, self.sibling = (str(uuid.uuid4()) for _ in range(3))
        self.turns = {}
        self.latest = {}

    def metadata(self, thread):
        child = thread != self.parent
        return {"id": thread, "name": "Offline child diagnostics" if not child else "Child work",
                "parentThreadId": self.parent if child else None,
                "agentNickname": "Quinn" if thread == self.child else "Nora",
                "status": {"type": "idle"}, "canAcceptDirectInput": not child}

    def notifications(self, text, parent_turn, user):
        def notify(method, thread, **params):
            return {"method": method, "params": {"threadId": thread, **params}}
        def turn(thread, status, items=None, error=None):
            previous = self.latest.get(thread, {})
            retained = previous.get("items", []) if previous.get("id") == self.turns[thread] else []
            value = {"id": self.turns[thread], "status": status,
                     "items": list(retained if items is None else items)}
            if error is not None:
                value["error"] = {"message": error}
            self.latest[thread] = value
            return value
        self.turns[self.parent] = parent_turn
        frames = [notify("turn/started", self.parent, turn=turn(self.parent, "inProgress")),
                  notify("item/completed", self.parent, turnId=parent_turn, item=user)]
        # The turn's record has it from here on, though its start didn't.
        turn(self.parent, "inProgress", [user])
        for thread in (self.child, self.sibling):
            self.turns[thread] = str(uuid.uuid4())
            frames.append(notify("turn/started", thread, turn=turn(thread, "inProgress", [
                {"id": "answer", "type": "agentMessage", "text": "Original child work"}])))
        raw = ("You've hit your session limit · resets 3:40pm (America/Vancouver)\n"
               "request-id: offline-child-original\nOriginal server diagnostics λ")
        if "unavailable" in text:
            raw += "\n" + "猫 original λ\n" * 100_000
        elif "large" in text:
            raw += "\n" + "猫 original λ\n" * 20_000 + "TAIL original λ"
        if "request-limit" in text:
            # Two more than the adapter's pending-request table holds; the turn
            # waits on them, as Codex does until each request is answered.
            return frames + [{"id": 1000 + index, **notify(
                "item/commandExecution/requestApproval", self.parent,
                turnId=parent_turn, itemId=f"limit-approval-{index}",
                command=f"echo pending {index}", availableDecisions=["accept", "decline"])}
                for index in range(130)]
        if "pending-approval" in text and "delete-with" not in text:
            # Quinn asks to run a command and waits on the person, as Codex
            # marks a thread whose approval is pending; its turn stays open
            # until the approval is answered, while the parent and Nora finish.
            frames.append(notify("thread/status/changed", self.child, status={
                "type": "active", "activeFlags": ["waitingOnApproval"]}))
            frames.append({"id": 73, **notify(
                "item/commandExecution/requestApproval", self.child,
                turnId=self.turns[self.child], itemId="child-approval",
                command="cargo test --workspace", availableDecisions=["accept", "decline"])})
        elif "delete-with-pending-approval" in text or "delete-with-late-approval" in text:
            approval = notify("item/commandExecution/requestApproval", self.child,
                              turnId=self.turns[self.child], itemId="child-approval",
                              command="echo child work", availableDecisions=["accept", "decline"])
            frames.extend([{**approval, "id": 71}, notify("thread/deleted", self.child)])
            if "delete-with-late-approval" in text:
                frames.append({**approval, "id": 72, "params": {
                    **approval["params"], "itemId": "late-approval", "command": "echo late child work"}})
        elif "closed-after-finish" in text:
            # Codex also closes a child thread once it has finished.
            frames.append(notify("turn/completed", self.child,
                                 turn=turn(self.child, "completed")))
            frames.append(notify("thread/closed", self.child))
        elif "disconnect" in text:
            frames.append(notify("thread/closed", self.child))
        elif "failed-turn" in text:
            frames.append(notify("turn/completed", self.child,
                                 turn=turn(self.child, "failed", error=raw)))
        else:
            retry = "retry" in text
            for flag in ([True] if retry else [False, None, "missing"]):
                params = {"threadId": self.child, "turnId": self.turns[self.child],
                          "error": {"message": "Reconnecting... 1/2" if retry else raw}}
                if flag != "missing":
                    params["willRetry"] = flag
                frames.append({"method": "error", "params": params})
            frames.append(notify("turn/completed", self.child,
                                 turn=turn(self.child, "completed" if retry and "retry-failed" not in text else "failed")))
        # Parent and sibling settle by their own genuine lifecycle frames.
        for thread in (self.sibling, self.parent):
            frames.append(notify("turn/completed", thread, turn=turn(thread, "completed")))
        return frames

    def request(self, frame, codex_home):
        identifier, method = frame.get("id"), frame.get("method")
        params = frame.get("params", {})
        if identifier is None or method is None:
            # A response to a server-initiated approval needs no reply.
            return []
        after = []
        if method == "initialize":
            result = {"userAgent": "cagents-offline-child-errors", "codexHome": codex_home}
        elif method in ("thread/start", "thread/resume"):
            thread = params.get("threadId", self.parent)
            if thread not in (self.parent, self.child, self.sibling):
                return [{"id": identifier, "error": {"code": -32602, "message": "Unknown fixture thread"}}]
            latest = self.latest.get(thread)
            result = {"thread": self.metadata(thread), "model": "fixture-mini",
                      "approvalPolicy": "on-request", "sandbox": {"type": "readOnly"},
                      "initialTurnsPage": {"data": [latest] if latest else [], "nextCursor": None}}
        elif method == "thread/read":
            result = {"thread": self.metadata(params["threadId"])}
        elif method == "model/list":
            result = {"data": [{"id": "fixture-mini", "model": "fixture-mini",
                       "displayName": "Fixture Codex"}], "nextCursor": None}
        elif method == "thread/list":
            result = {"data": [self.metadata(t) for t in (self.child, self.sibling)], "nextCursor": None}
        elif method == "thread/turns/list":
            latest = self.latest.get(params.get("threadId"))
            result = {"data": [latest] if latest else [], "nextCursor": None}
        elif method in ("skills/list", "thread/queue/list"):
            result = {"data": [], "nextCursor": None}
        elif method == "account/read":
            result = {"account": {"type": "chatgpt", "email": "fixture@invalid", "planType": "free"}}
        elif method == "turn/start":
            if params.get("threadId") != self.parent:
                return [{"id": identifier, "error": {"code": -32602, "message": "Prompt the fixture parent"}}]
            if "auth-required" in json.dumps(params.get("input", [])):
                return [{"id": identifier, "error": {
                    "code": -32000, "message": "Not logged in. Sign in again to continue."}}]
            turn = str(uuid.uuid4())
            result = {"turn": {"id": turn, "status": "inProgress", "items": []}}
            after = self.notifications(json.dumps(params.get("input", [])), turn, user_message(params, turn))
        elif method in ("thread/unsubscribe", "turn/interrupt"):
            result = {}
        else:
            return [{"id": identifier, "error": {"code": -32601, "message": "Unsupported offline fixture method"}}]
        return [{"id": identifier, "result": result}, *after]


class SaturatedChildren(Scenario):
    """Two settled children in the opposite order to their thread IDs."""

    def __init__(self):
        super().__init__()
        self.kept, self.evicted, self.extra, self.new = (
            str(uuid.UUID(int=value)) for value in (255, 1, 128, 129)
        )
        self.names = {self.kept: "Atlas", self.evicted: "Briar"}
        self.names.update((str(uuid.UUID(int=index)), f"Worker {index - 1:02}")
                          for index in range(2, 32))
        self.names.update({self.extra: "Cedar", self.new: "Dune"})
        self.active = set(self.names) - {self.kept, self.evicted, self.extra}

    def metadata(self, thread):
        if thread == self.parent:
            return {**super().metadata(thread), "name": "Capacity review"}
        return {"id": thread, "parentThreadId": self.parent,
                "agentNickname": self.names[thread],
                "status": {"type": "active" if thread in self.active else "idle"}}

    def request(self, frame, codex_home):
        identifier, method = frame.get("id"), frame.get("method")
        params = frame.get("params", {})
        thread = params.get("threadId")
        if identifier is not None and method == "thread/list":
            names = list(self.names)
            ids = [self.extra] if params.get("cursor") else names[:32]
            return [{"id": identifier, "result": {"data": [self.metadata(key) for key in ids],
                    "nextCursor": None if params.get("cursor") else "overflow"}}]
        if identifier is not None and method == "thread/resume" and thread in self.names:
            status = "inProgress" if thread in self.active else "completed"
            text = f"{self.names[thread]} reviewed the dependency list."
            if thread == self.kept and thread not in self.active:
                status = "failed"
            turn = {"id": f"turn-{thread}", "status": status, "itemsView": "full",
                    "items": [{"id": "report", "type": "agentMessage", "text": text}]}
            return [{"id": identifier, "result": {"thread": self.metadata(thread),
                    "model": "fixture-mini", "initialTurnsPage": {"data": [turn], "nextCursor": None}}}]
        if identifier is not None and method == "turn/interrupt" and thread == self.extra:
            if params.get("turnId") != "cedar-restart" or self.extra not in self.active:
                return [{"id": identifier, "error": {"code": -32602, "message": "No such active turn"}}]
            self.active.remove(self.extra)
            return [{"id": identifier, "result": {}},
                    {"method": "turn/completed", "params": {"threadId": self.extra,
                        "turn": {"id": "cedar-restart", "status": "interrupted", "items": []}}}]
        return super().request(frame, codex_home)

    def notifications(self, text, parent_turn, user):
        def notify(method, thread, **params):
            return {"method": method, "params": {"threadId": thread, **params}}

        def turn(thread, status):
            return {"id": thread, "status": status, "items": []}

        def item(thread, turn_id, **fields):
            return notify("item/completed", thread, turnId=turn_id, item=fields)

        frames = [notify("turn/started", self.parent, turn=turn(parent_turn, "inProgress")),
                  item(self.parent, parent_turn, **user)]
        if "Add a subagent" in text:
            frames.append(item(self.parent, parent_turn, type="subAgentActivity", id="spawn",
                               kind="started", agentThreadId=self.new, agentNickname="Dune"))
            frames.append(item(self.kept, f"turn-{self.kept}", type="agentMessage", id="late",
                               text="Atlas identified the dependency mismatch."))
            answer = "Dune joined the review."
        elif "Restart Cedar" in text:
            # The remaining settled subscription is busy again, leaving no
            # capacity for Cedar when its activity reaches the parent.
            self.active.add(self.kept)
            frames.append(notify("turn/started", self.kept, turn=turn("atlas-restart", "inProgress")))
            frames.append(item(self.parent, parent_turn, type="subAgentActivity", id="restart",
                               kind="interacted", agentThreadId=self.extra, agentNickname="Cedar"))
            self.active.add(self.extra)
            frames.append(notify("turn/started", self.extra,
                                 turn=turn("cedar-restart", "inProgress")))
            answer = "Cedar resumed the review."
        else:
            answer = "The review is ready."
        frames.append(item(self.parent, parent_turn, type="agentMessage", id="answer", text=answer))
        frames.append(notify("turn/completed", self.parent, turn=turn(parent_turn, "completed")))
        return frames


def serve(connection, codex_home, scenario, request_lock):
    header = bytearray()
    while b"\r\n\r\n" not in header:
        header.extend(transport.exact(connection, 1))
        if len(header) > 16384:
            raise ValueError("fixture handshake exceeds limit")
    key = next(line.split(b":", 1)[1].strip() for line in header.split(b"\r\n")
               if line.lower().startswith(b"sec-websocket-key:"))
    accept = transport.base64.b64encode(transport.hashlib.sha1(
        key + b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest())
    connection.sendall(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: " + accept + b"\r\n\r\n")
    while True:
        request = transport.receive(connection, lambda payload: connection.sendall(transport.frame(payload, opcode=10)))
        with request_lock:
            responses = scenario.request(request, codex_home)
        for response in responses:
            connection.sendall(transport.frame(response))


def main():
    require_fixture_home("CODEX_HOME")
    if "--version" in sys.argv:
        print("codex-cli 0.162.0 (offline child-error fixture)")
        return
    root = Path(os.environ["CAGENTS_CHILD_ERROR_FIXTURE_ROOT"]).resolve(strict=True)
    home = Path(os.environ["CODEX_HOME"]).resolve(strict=True)
    runtime = Path(os.environ["XDG_RUNTIME_DIR"]).resolve(strict=True)
    for private in (root, runtime):
        if private.stat().st_uid != os.getuid() or private.stat().st_mode & 0o077:
            raise SystemExit("fixture requires private owned root/runtime directories")
    if not home.is_relative_to(root):
        raise SystemExit("fixture CODEX_HOME must be beneath its private root")
    args = sys.argv[1:]
    address = next((arg.split("=", 1)[1] for arg in args if arg.startswith("--listen=")), None)
    if "--listen" in args:
        address = args[args.index("--listen") + 1]
    if not address or not address.startswith("unix://"):
        raise SystemExit("fixture requires --listen unix://PATH")
    path = Path(address[len("unix://"):])
    if not transport.private_listener(path.parent, runtime) or path.exists() or path.is_symlink():
        raise SystemExit("fixture requires a fresh socket beneath its private runtime")
    listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    listener.bind(str(path))
    listener.listen()
    scenario = SaturatedChildren() if (home / "fixture-saturated-children").is_file() else Scenario()
    request_lock = threading.Lock()
    while True:
        connection, _ = listener.accept()
        def worker(connection=connection):
            try:
                serve(connection, os.environ["CODEX_HOME"], scenario, request_lock)
            except (EOFError, ConnectionError):
                pass
            finally:
                connection.close()
        threading.Thread(target=worker, daemon=True).start()


if __name__ == "__main__":
    main()
