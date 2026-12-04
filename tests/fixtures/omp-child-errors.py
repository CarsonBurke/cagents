#!/usr/bin/python3
"""Offline Oh My Pi RPC peer (`omp --mode rpc-ui`) with two failed subagents.

It answers the requests cagents' OMP adapter sends, over stdio, without a
provider, account, model or network. Its one conversation has finished a turn
in which two subagents failed with oversized provider diagnostics:

  Retained worker  a diagnostic larger than the child transcript budget but
                   within the daemon's per-original quota, so the daemon keeps
                   the original and the child shows a shortened preview
  Refused worker   a diagnostic larger than that quota, so only the preview
                   is kept

Each diagnostic ends with a line naming its byte count, which the preview
leaves out; a copy holding that line holds the whole original. The prompt
`retry-cannot-start` adds a worker whose retry fails before a second agent end.
`full-child-history` fills its live buffer before sending the saved transcript.
`hold-for-update` keeps a turn active until the client aborts it.
With `.config/fixture-omp-history-retry`, branching publishes a partial page
whose cursor is refused as busy and then stale before the replacement loads.
`--resume ID` reopens the conversation as ID; otherwise each process starts a
new one.

Run it through tests/fixtures/fixture-omp.sh, which checks that HOME is a
marked fixture home. It writes nothing.
"""

import json
from base64 import b64encode
import sys
import uuid
from pathlib import Path

sys.dont_write_bytecode = True
for _fixture_parent in Path(__file__).resolve().parents:
    if (_fixture_parent / "scripts/fixture_home.py").is_file():
        sys.path.insert(0, str(_fixture_parent / "scripts"))
        break
from fixture_home import require_fixture_home

# The daemon keeps a child item's original when it exceeds the 64 KiB child
# history budget, up to 1 MiB per original (crates/cagents-chat-host/src/chat/runtime/child_diagnostics.rs).
RETAINED_BYTES = 96 * 1024
REFUSED_BYTES = 1024 * 1024 + 64 * 1024
RPC_FRAME_BYTES = 1024 * 1024
RPC_CHUNK_BYTES = 256 * 1024
FIRST_LINE = "The fixture request failed."
RETRY_CHILD = "retry-worker"
RETRY_TASK = "Check the offline retry path."
RETRY_ERROR = "The provider ran out of quota."


def diagnostic(size):
    """A provider failure of at least `size` UTF-8 bytes with a unique last line."""
    lines = [FIRST_LINE]
    total = len(FIRST_LINE.encode())
    index = 0
    while total < size:
        line = f"{index:05}: Provider response from the offline fixture. request-id: local-λ"
        lines.append(line)
        total += len(line.encode()) + 1
        index += 1
    body = "\n".join(lines)
    ending = f"\nEND of the original diagnostic: {len(body.encode())} bytes before this line."
    return body + ending


CHILDREN = {
    "retained-worker": ("Retained worker", RETAINED_BYTES),
    "refused-worker": ("Refused worker", REFUSED_BYTES),
}


def message(role, timestamp, text=None, error=None):
    value = {"role": role, "timestamp": timestamp}
    if error is None:
        value["content"] = [{"type": "text", "text": text}]
    else:
        value.update(content=[], stopReason="error", errorMessage=error)
    if role == "assistant" and error is None:
        value["stopReason"] = "stop"
    return value


class Peer:
    def __init__(self, session, large_history, history_retry):
        self.session = session
        self.large_history = large_history
        self.history_retry = history_retry
        self.branch_pages = None
        self.busy_state = False
        self.chunk_id = 0
        self.clock = 100
        self.retry_status = None
        self.delay_child_history = False
        self.held_turn = None
        self.history = [
            message("user", 1, "Start both offline workers."),
            message("assistant", 2, "Both workers failed. Their diagnostics are in their tabs."),
        ]

    def send(self, frame):
        encoded = json.dumps(frame, ensure_ascii=False, separators=(",", ":"))
        if self.large_history and frame.get("command") == "get_messages_page":
            body = encoded.encode()
            if len(body) + 1 > RPC_FRAME_BYTES:
                self.chunk_id += 1
                count = (len(body) + RPC_CHUNK_BYTES - 1) // RPC_CHUNK_BYTES
                for index, offset in enumerate(range(0, len(body), RPC_CHUNK_BYTES)):
                    self.send({
                        "type": "rpc_chunk",
                        "chunkId": f"rpc-{self.chunk_id}",
                        "index": index,
                        "count": count,
                        "byteLength": len(body),
                        "data": b64encode(body[offset:offset + RPC_CHUNK_BYTES]).decode(),
                    })
                return
        sys.stdout.write(encoded + "\n")
        sys.stdout.flush()

    def answer(self, request, data=None, error=None, code=None):
        frame = {"type": "response", "id": request.get("id"), "command": request.get("type")}
        if error is None:
            frame.update(success=True, data={} if data is None else data)
        else:
            frame.update(success=False, error=error)
            if code is not None:
                frame["code"] = code
        self.send(frame)

    def state(self):
        return {
            "sessionId": self.session,
            "sessionName": "Saved OMP output" if self.large_history else "OMP diagnostic fixture",
            "isStreaming": self.held_turn is not None or self.busy_state,
            "isCompacting": False,
            "model": {"provider": "fixture", "id": "offline", "name": "Offline fixture"},
            "thinkingLevel": "off",
            "contextUsage": {"tokens": 0, "contextWindow": 200000},
        }

    def history_page(self, request):
        if self.branch_pages is not None:
            self.branch_pages += 1
            if self.branch_pages == 1:
                self.answer(request, {"messages": [message("user", 1, "Superseded branch history")],
                                      "nextCursor": "branch-cursor", "totalMessages": 2})
                return
            if self.branch_pages == 2:
                self.busy_state = True
                self.answer(request, error="Cannot page messages while the session is changing",
                            code="session_busy")
                return
            if request.get("cursor") == "branch-cursor":
                self.answer(request, error="RPC message cursor is stale", code="stale_cursor")
                return
        if not self.large_history:
            self.answer(request, {"messages": self.history, "nextCursor": None})
            return
        cursor = request.get("cursor")
        if cursor is None:
            call = message("assistant", 2, "")
            call["content"] = [{"type": "toolCall", "id": "saved-scan", "name": "bash",
                                "arguments": {"command": "collect records"}}]
            messages = [message("user", 1, "Collect the saved records."), call]
            next_cursor = "saved-result"
        elif cursor == "saved-result":
            result = message("toolResult", 3, "Offline record\n" * (17 * 1024 * 1024 // 15))
            result.update(toolCallId="saved-scan", toolName="bash")
            messages = [result]
            next_cursor = "saved-summary"
        else:
            messages = [message("assistant", 4, "Finished collecting the saved records.")]
            next_cursor = None
        self.answer(request, {"messages": messages, "nextCursor": next_cursor, "totalMessages": 4})

    def prompt(self, request):
        if self.held_turn is not None:
            self.answer(request, error="A fixture turn is already active.")
            return
        self.answer(request)
        self.clock += 2
        prompt = str(request.get("message", ""))
        user = message("user", self.clock - 1, prompt)
        self.history.append(user)
        self.send({"type": "agent_start"})
        self.send({"type": "message_start", "message": user})
        self.send({"type": "message_end", "message": user})
        if prompt == "hold-for-update":
            self.held_turn = user
            return
        announce_retry = prompt in {"retry-cannot-start", "full-child-history"} and self.retry_status is None
        if announce_retry:
            self.retry_status = "running"
            self.delay_child_history = prompt == "full-child-history"
        reply = message("assistant", self.clock, "The offline fixture has nothing more to run.")
        self.finish(user, reply, announce_retry=announce_retry)

    def finish(self, user, reply, *, announce_retry=False):
        self.history.append(reply)
        self.send({"type": "message_start", "message": reply})
        self.send({"type": "message_end", "message": reply})
        if announce_retry:
            self.send({"type": "subagent_lifecycle", "payload": self.retry_worker()})
        self.send({"type": "agent_end", "isTerminal": True, "messages": [user, reply]})

    def abort(self, request):
        self.answer(request)
        if self.held_turn is None:
            return
        user, self.held_turn = self.held_turn, None
        reply = message("assistant", self.clock, "The fixture turn was interrupted.")
        reply["stopReason"] = "aborted"
        self.finish(user, reply)

    def retry_worker(self):
        return {"id": RETRY_CHILD, "agent": "task", "description": "Retry worker",
                "task": RETRY_TASK, "status": self.retry_status}

    def delayed_retry_messages(self, request):
        text = "Live child output arrived while its earlier transcript was still loading. "
        text += "The child then reported its final status without starting another retry."
        earlier = message("user", 10, "Earlier saved child prompt")
        latest = message("assistant", 11, text)
        if self.retry_status == "failed":
            self.answer(request, {"messages": [earlier, latest]})
            return
        for index in range(127):
            partial = message("assistant", 11, text[:index + 1])
            event = {"type": "message_update", "assistantMessageEvent": {
                "type": "text_delta", "contentIndex": 0, "partial": partial,
                "delta": text[index:index + 1],
            }}
            self.send({"type": "subagent_event", "payload": {"id": RETRY_CHILD, "event": event}})
        finished = {"type": "message_end", "message": latest}
        self.send({"type": "subagent_event", "payload": {"id": RETRY_CHILD, "event": finished}})
        self.retry_status = "failed"
        self.send({"type": "subagent_progress", "payload": self.retry_worker()})
        self.send({"type": "subagent_lifecycle", "payload": self.retry_worker()})
        self.answer(request, {"messages": [earlier]})

    def retry_messages(self, request):
        user = message("user", 10, RETRY_TASK)
        failed = message("assistant", 11, error=RETRY_ERROR)
        if self.retry_status == "failed":
            self.answer(request, {"messages": [user, failed]})
            return
        self.answer(request, {"messages": [user]})
        for event in (
            {"type": "agent_start"},
            {"type": "message_end", "message": failed},
            {"type": "agent_end", "isTerminal": False, "messages": [user, failed]},
            {"type": "auto_retry_end", "success": False, "attempt": 1,
             "finalError": "The retry continuation could not start."},
        ):
            self.send({"type": "subagent_event", "payload": {"id": RETRY_CHILD, "event": event}})
        self.retry_status = "failed"
        self.send({"type": "subagent_lifecycle", "payload": self.retry_worker()})

    def handle(self, request):
        kind = request.get("type")
        if kind == "negotiate_protocol":
            self.answer(request, {"protocolVersion": 2})
        elif kind == "set_subagent_subscription":
            self.answer(request, {"level": request.get("level", "events")})
        elif kind == "get_state":
            self.answer(request, self.state())
            self.busy_state = False
        elif kind == "get_available_models":
            self.answer(request, {"models": [self.state()["model"]]})
        elif kind == "get_available_commands":
            self.answer(request, {"commands": []})
        elif kind == "get_session_stats":
            self.answer(request, {"tokens": {"input": 0, "output": 0}})
        elif kind == "get_messages_page":
            self.history_page(request)
        elif kind == "get_subagents":
            if self.large_history or self.history_retry:
                self.answer(request, {"subagents": []})
                return
            children = [
                {"id": child, "agent": "task", "description": name,
                 "task": f"{name}: run the offline check", "status": "failed"}
                for child, (name, _) in CHILDREN.items()
            ]
            if self.retry_status is not None:
                children.append(self.retry_worker())
            self.answer(request, {"subagents": children})
        elif kind == "get_subagent_messages":
            if request.get("subagentId") == RETRY_CHILD and self.retry_status is not None:
                if self.delay_child_history:
                    self.delayed_retry_messages(request)
                else:
                    self.retry_messages(request)
                return
            child = CHILDREN.get(request.get("subagentId"))
            if child is None:
                self.answer(request, error="Unknown subagent")
                return
            name, size = child
            self.answer(request, {"messages": [
                message("user", 10, f"{name}: run the offline check"),
                message("assistant", 11, error=diagnostic(size)),
            ]})
        elif kind == "prompt":
            self.prompt(request)
        elif kind == "abort":
            self.abort(request)
        elif self.history_retry and kind == "get_branch_messages":
            self.answer(request, {"messages": [{"entryId": "opening", "text": "Start both offline workers."}]})
        elif self.history_retry and kind == "branch" and request.get("entryId") == "opening":
            self.session = str(uuid.uuid4())
            self.branch_pages = 0
            self.history = [message("assistant", 2, "The branch history is ready.")]
            self.answer(request, {"text": "Start both offline workers.", "cancelled": False})
        else:
            self.answer(request)


def main(arguments):
    home = require_fixture_home("HOME")
    session = str(uuid.uuid4())
    for index, argument in enumerate(arguments):
        if argument in ("--resume", "-r") and index + 1 < len(arguments):
            session = arguments[index + 1]
        elif argument.startswith("--resume="):
            session = argument.split("=", 1)[1]
    peer = Peer(session, (home / ".config/fixture-omp-large-history").is_file(),
                (home / ".config/fixture-omp-history-retry").is_file())
    peer.send({"type": "ready"})
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            request = json.loads(line)
        except json.JSONDecodeError:
            continue
        if isinstance(request, dict):
            peer.handle(request)


if __name__ == "__main__":
    main(sys.argv[1:])
