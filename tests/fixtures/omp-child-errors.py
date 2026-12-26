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
`delegated-work` plans, starts two agents and a background command, messages one
agent, waits, and gets their results, an agent's message and a compaction, each
worded for the model as Oh My Pi words it.
`full-child-history` fills its live buffer before sending the saved transcript.
`late-child-end` sends a saved reply before the live end of that same reply.
`hold-for-update` keeps a turn active until the client aborts it, or until
`.config/fixture-omp-release-hold` exists in the fixture home, which the peer
then removes.
`yield-until-stop` emits a legacy nonterminal agent end, then acknowledges Stop
without emitting a terminal event or prompt result.
`refuse-while-working` starts an extension turn before refusing the prompt.
`/legacy-reservation` acknowledges an extension command without starting a turn.
`yield-before-result` emits a background reply before the original prompt result.
`late-failed-result` fails that prompt while the background reply succeeds.
`late-failed-result-after-switch` moves the background reply to a new conversation.
`fixture-omp-stale-roster` in the fixture's .config replays a roster reply
that arrives after its detached worker has finished.
`same-timestamp` delivers two queued user messages in the same millisecond.
`fixture-omp-same-timestamp` in the fixture home config includes that turn in
the saved history.
`/wait-for-extension`, which the command catalog lists as an extension
command, is acknowledged as legacy OMP does, without `agentInvoked`. An
independent extension delivery and its reply, with token usage, then finish
and the peer reports idle, while the command's own result stays pending until
`.config/fixture-omp-release-extension` exists in the fixture home. The peer
then sends the matching local-only `prompt_result`.
`/offline-custom`, `/offline-mcp` and the unadvertised `/offline-late-mcp`
each finish an independent turn while a legacy slash result stays pending.
With `.config/fixture-omp-history-retry`, branching publishes a partial page
whose cursor is refused as busy and then stale before the replacement loads.
With `.config/fixture-omp-compacted`, the conversation was compacted: only its
summary and last messages are paged, and its session file holds the rest.
`--resume ID` reopens the conversation as ID; otherwise each process starts a
new one.

Run it through tests/fixtures/fixture-omp.sh, which checks that HOME is a
marked fixture home. It writes nothing but the compacted conversation's session
file, under that home's `.omp`, and, where `.config/fixture-omp-frames.log`
exists there, that log: each process adds its arguments to it, and every
request it receives, as one JSON line each.
"""

import json
from base64 import b64encode
import sys
import threading
import time
import uuid
from datetime import datetime, timezone
from pathlib import Path

sys.dont_write_bytecode = True
for _fixture_parent in Path(__file__).resolve().parents:
    if (_fixture_parent / "scripts/fixture_home.py").is_file():
        sys.path.insert(0, str(_fixture_parent / "scripts"))
        break
from fixture_home import open_fixture_write, require_fixture_home, unlink_fixture_file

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
HISTORY_CHILD = "history-worker"
HISTORY_TASK = "Read the offline records."
ROSTER_CHILD = "roster-worker"
ROSTER_TASK = "Check the saved records."
DELEGATED = {"Parser": "Check the parser", "Index": "Check the index"}
EXTENSION_COMMAND = "wait-for-extension"
EXTENSION_RELEASE = ".config/fixture-omp-release-extension"
HOLD_RELEASE = ".config/fixture-omp-release-hold"
FRAMES_LOG = ".config/fixture-omp-frames.log"
ASYNC_COMMANDS = {"offline-custom": "custom", "offline-mcp": "mcp_prompt"}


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


def written(milliseconds):
    """A time as Oh My Pi's session file has it."""
    at = datetime.fromtimestamp(milliseconds / 1000, timezone.utc)
    return at.isoformat(timespec="milliseconds").replace("+00:00", "Z")


def same_timestamp_messages(timestamp):
    return [
        message("user", timestamp, "Please keep the first queued message."),
        message("user", timestamp, "Please keep the second queued message."),
    ]


class Peer:
    def __init__(self, session, large_history, stale_roster, saved_same_timestamp, history_retry, compacted, home):
        self.session = session
        self.home = home
        self.output = threading.RLock()
        self.extension_thread = None
        self.large_history = large_history
        self.stale_roster = stale_roster and not large_history
        self.roster_sent = False
        self.history_retry = history_retry
        self.branch_pages = None
        self.busy_state = False
        self.chunk_id = 0
        self.clock = 100
        self.retry_status = None
        self.delay_child_history = False
        self.held_turn = None
        self.yielded = False
        self.modern = False
        self.prompt_id = None
        self.switched_prompt = None
        self.switched = False
        self.input_tokens = 0
        self.output_tokens = 0
        self.todo = []
        self.history = [
            message("user", 1, "Start both offline workers."),
            message("assistant", 2, "Both workers failed. Their diagnostics are in their tabs."),
        ]
        if self.stale_roster:
            self.history = [
                message("user", 1, "Check the saved records in the background."),
                message("assistant", 2, "I delegated the check to a background worker."),
            ]
        if saved_same_timestamp:
            self.clock += 2
            self.history.append(message("user", self.clock - 1, "same-timestamp"))
            self.history.extend(same_timestamp_messages(self.clock))
            self.history.append(message("assistant", self.clock + 1, "The queued messages were delivered."))
        self.session_file = None
        if compacted:
            self.compacted_history()

    def compacted_history(self):
        """A long conversation reopened from the summary that replaced most of it."""
        saved = [message("user", 1, "Survey the lighthouse before anything else."),
                 message("assistant", 2, "The lighthouse is surveyed.")]
        for step in range(2, 125):
            saved.append(message("user", step * 2 - 1, f"Check part {step} of the harbour."))
            saved.append(message("assistant", step * 2, f"Part {step} of the harbour is sound."))
        self.clock = 1000
        summary = "The lighthouse and the harbour were checked part by part."
        lines = [{"type": "session", "id": self.session, "cwd": str(self.home / "project")}]
        parent = None
        for number, item in enumerate(saved):
            entry = f"entry-{number}"
            lines.append({"type": "message", "id": entry, "parentId": parent,
                          "timestamp": written(item["timestamp"]), "message": item})
            parent = entry
        lines.append({"type": "compaction", "id": "compacted", "parentId": parent,
                      "timestamp": written(self.clock), "summary": summary,
                      "firstKeptEntryId": f"entry-{len(saved) - 6}", "tokensBefore": 100000})
        sessions = self.home / ".omp/agent/sessions/fixture"
        sessions.mkdir(parents=True, exist_ok=True)
        self.session_file = sessions / f"2026-01-01T00-00-00-000Z_{self.session}.jsonl"
        self.session_file.write_text("".join(json.dumps(line) + "\n" for line in lines))
        self.history = [{"role": "compactionSummary", "timestamp": self.clock, "summary": summary},
                        *saved[-6:]]

    def send(self, frame):
        with self.output:
            # A late receipt must wait until an entire chunk sequence is sent.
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
        name = "OMP diagnostic fixture"
        if self.large_history:
            name = "Saved OMP output"
        elif self.stale_roster:
            name = "OMP roster fixture"
        state = {
            "sessionId": self.session,
            "sessionName": name,
            "isStreaming": self.held_turn is not None or self.busy_state,
            "isCompacting": False,
            "model": {"provider": "fixture", "id": "offline", "name": "Fixture Oh My Pi"},
            "thinkingLevel": "off",
            "contextUsage": {"tokens": 0, "contextWindow": 200000},
            "todoPhases": self.todo,
        }
        if self.switched:
            state["sessionName"] = "OMP switched conversation"
        if self.session_file is not None:
            state["sessionFile"] = str(self.session_file)
        if self.modern:
            state["isSettled"] = self.held_turn is None and not self.busy_state
        return state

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
        if self.held_turn is not None or self.yielded:
            self.answer(request, error="A fixture turn is already active.")
            return
        prompt = str(request.get("message", ""))
        if prompt.strip() == f"/{EXTENSION_COMMAND}":
            self.extension_command(request)
            return
        refuse = prompt == "refuse-while-working"
        self.prompt_id = None if refuse else request.get("id")
        if not refuse:
            self.answer(request)
        if prompt == "/legacy-reservation":
            # An older peer accepted an extension command but never ran a turn.
            return
        self.clock += 2
        command = prompt.partition(" ")[0]
        independent = command == "/offline-late-mcp" or (
            command.startswith("/") and command[1:] in ASYNC_COMMANDS
        )
        if independent:
            self.prompt_id = None
            prompt = "An extension delivered an independent prompt."
        user = message("user", self.clock - 1, "Run the extension's check." if refuse else prompt)
        self.history.append(user)
        self.send({"type": "agent_start"})
        self.send({"type": "message_start", "message": user})
        self.send({"type": "message_end", "message": user})
        if prompt == "same-timestamp":
            queued = same_timestamp_messages(self.clock)
            for queued_user in queued:
                self.history.append(queued_user)
                self.send({"type": "message_start", "message": queued_user})
                self.send({"type": "message_end", "message": queued_user})
            reply = message("assistant", self.clock + 1, "The queued messages were delivered.")
            self.finish(user, reply, queued=queued)
            return
        if refuse or prompt == "hold-for-update":
            self.held_turn = user
            if refuse:
                reason = "Another turn is already running."
                self.answer(request, error=reason)
                self.answer(request)
                self.send({"type": "prompt_result", "id": request["id"], "status": "error",
                           "agentInvoked": False, "error": {"message": reason}})
            else:
                threading.Thread(target=self.release_hold, args=(user,), daemon=True).start()
            return
        if prompt == "yield-until-stop":
            self.yielded = True
            reply = message("assistant", self.clock, "Paused before the next step.")
            self.history.append(reply)
            self.send({"type": "message_end", "message": reply})
            self.send({"type": "agent_end", "isTerminal": False, "messages": [user, reply]})
            return
        if prompt in {"yield-before-result", "late-failed-result", "late-failed-result-after-switch"}:
            self.yield_before_result(request, user, prompt)
            return
        if prompt == "delegated-work":
            self.delegated_work(user)
            return
        if prompt == "late-child-end":
            self.send({"type": "subagent_lifecycle", "payload": {
                "id": HISTORY_CHILD, "agent": "task", "description": "History worker",
                "task": HISTORY_TASK, "status": "started",
            }})
            self.finish(user, message("assistant", self.clock, "Open History worker to read the report."))
            return
        announce_retry = prompt in {"retry-cannot-start", "full-child-history"} and self.retry_status is None
        if announce_retry:
            self.retry_status = "running"
            self.delay_child_history = prompt == "full-child-history"
        if independent:
            reply = message("assistant", self.clock, "This reply belongs to the independent turn.")
            reply["usage"] = {"input": 31, "output": 17}
            self.input_tokens += 31
            self.output_tokens += 17
        else:
            reply = message("assistant", self.clock, "The offline fixture has nothing more to run.")
        self.finish(user, reply, announce_retry=announce_retry)

    def deliver(self, item):
        self.clock += 1
        item["timestamp"] = self.clock
        self.history.append(item)
        self.send({"type": "message_start", "message": item})
        self.send({"type": "message_end", "message": item})

    def call(self, name, arguments, output, details=None):
        self.clock += 1
        call_id = f"call-{self.clock}"
        request = message("assistant", self.clock, "")
        request["content"] = [{"type": "toolCall", "id": call_id, "name": name, "arguments": arguments}]
        request["stopReason"] = "toolUse"
        self.deliver(request)
        self.send({"type": "tool_execution_start", "toolCallId": call_id, "toolName": name,
                   "args": arguments})
        result = {"content": [{"type": "text", "text": output}], "details": details or {}}
        self.send({"type": "tool_execution_end", "toolCallId": call_id, "toolName": name,
                   "result": result, "isError": False})
        self.deliver({"role": "toolResult", "toolCallId": call_id, "toolName": name,
                      "isError": False, **result})

    def delegated(self, name, status):
        self.send({"type": "subagent_lifecycle", "payload": {
            "id": name, "agent": "task", "description": DELEGATED[name],
            "task": DELEGATED[name], "status": status, "detached": True,
        }})

    def delegated_work(self, user):
        def result(agent, status, body):
            return (f'<task-result id="{agent}" agent="task" status="{status}" duration="9s">\n'
                    f"<output>\n{body}\n</output>\n</task-result>")

        self.todo = [{"name": "Records", "tasks": [
            {"content": "Check the parser", "status": "completed"},
            {"content": "Check the index", "status": "in_progress"},
            {"content": "Write the summary", "status": "pending"},
        ]}]
        self.call("todo", {"op": "start", "task": "Check the index"}, "Updated.",
                  {"op": "start", "phases": self.todo})
        self.call("task", {"agent": "task", "tasks": [
            {"name": name, "agent": "task", "task": task} for name, task in DELEGATED.items()
        ]}, "Started 2 background jobs.", {"async": {"state": "running", "jobId": "Parser", "type": "task"}})
        for name in DELEGATED:
            self.delegated(name, "started")
        self.call("hub", {"op": "send", "to": "Parser", "message": "Look at **empty** records too."},
                  "Delivered to 1 peer(s):\n- Parser: injected")
        self.call("hub", {"op": "wait", "ids": ["Parser"]},
                  "## Completed (1)\n\n### Parser [task] — completed\nLabel: Parser\n```\n"
                  + result("Parser", "completed", "Empty records parse.") + "\n```")
        self.deliver({"role": "custom", "customType": "irc:incoming", "display": True,
                      "content": "<irc>\nIncoming IRC message from agent `Index`:\n\n"
                                 "Two entries are out of order.\n\nReply via `hub`\n</irc>",
                      "details": {"id": "a1", "from": "Index",
                                  "message": "Two entries are out of order."}})
        for name in DELEGATED:
            self.delegated(name, "completed")
        jobs = [{"jobId": "Index", "type": "task", "label": "Index"},
                {"jobId": "bg_1", "type": "bash", "label": "make check"}]
        self.deliver({"role": "custom", "customType": "async-result", "display": True,
                      "attribution": "agent", "details": {"jobs": jobs},
                      "content": "<system-notice>\n2 background jobs have completed. Resume your work "
                                 "using the results below.\n\n── Job Index (Index) ──\n"
                                 + result("Index", "completed", "The index is **sorted** again.")
                                 + "\n── Job bg_1 (make check) ──\n2 checks failed\n\n"
                                   "Command exited with code 2\n</system-notice>"})
        self.send({"type": "auto_compaction_start", "reason": "threshold"})
        summary = "The parser and the index were checked."
        self.send({"type": "auto_compaction_end", "aborted": False, "willRetry": False,
                   "result": {"summary": summary, "tokensBefore": 90000}})
        self.clock += 1
        self.finish(user, message("assistant", self.clock,
                                  "The index is sorted again. Two checks still fail."))

    def extension_command(self, request):
        """Hold an extension command's result past an independent turn."""
        if self.extension_thread is not None and self.extension_thread.is_alive():
            self.answer(request, error="A fixture extension command is already pending.")
            return
        # Legacy OMP acknowledges a prompt without saying whether it reached
        # the agent, and an extension consumes its own slash command.
        self.answer(request)
        self.clock += 2
        delivery = {"role": "custom", "customType": "extension-delivery", "display": True,
                    "timestamp": self.clock - 1,
                    "content": "The offline extension delivered a background check."}
        reply = message("assistant", self.clock,
                        "The background check passed; nothing needs changing.")
        reply["usage"] = {"input": 31, "output": 17, "cost": {"total": 0.001}}
        self.history += [delivery, reply]
        self.send({"type": "agent_start"})
        for item in (delivery, reply):
            self.send({"type": "message_start", "message": item})
            self.send({"type": "message_end", "message": item})
        self.send({"type": "agent_end", "isTerminal": True, "messages": [delivery, reply]})
        self.extension_thread = threading.Thread(
            target=self.release_extension, args=(request.get("id"),), daemon=True,
        )
        self.extension_thread.start()

    def release_extension(self, request):
        release = self.home / EXTENSION_RELEASE
        while not release.exists():
            time.sleep(0.5)
        self.send({"type": "prompt_result", "id": request, "agentInvoked": False})

    def emit_reply(self, reply):
        self.history.append(reply)
        self.send({"type": "message_start", "message": reply})
        self.send({"type": "message_end", "message": reply})

    def yield_before_result(self, request, user, scenario):
        self.modern = True
        reply = message("assistant", self.clock, "The requested review is complete.")
        reply["usage"] = {"input": 11, "output": 3}
        self.emit_reply(reply)
        self.send({"type": "agent_end", "isTerminal": False, "yielded": True,
                   "awaitingAsyncWork": True, "messages": [user, reply]})
        if scenario == "late-failed-result-after-switch":
            self.session = str(uuid.uuid4())
            self.history = []
            self.switched = True
            self.switched_prompt = request
            self.send({"type": "queue_update"})
            return
        self.background_reply(request, user if scenario == "yield-before-result" else None)

    def background_reply(self, request, hold, *, switched=False):
        if self.prompt_id == request["id"]:
            self.prompt_id = None
        self.send({"type": "agent_start"})
        self.clock += 1
        text = "The background file scan is still working." if hold else "The background file scan finished."
        background = message("assistant", self.clock, text)
        background["usage"] = {"input": 97, "output": 61}
        self.emit_reply(background)
        self.clock += 1
        if hold:
            self.held_turn = hold
            self.send({"type": "prompt_result", "id": request["id"], "status": "completed",
                       "agentInvoked": True, "sessionSettled": False})
        else:
            self.send({"type": "prompt_result", "id": request["id"], "status": "error",
                       "agentInvoked": True, "sessionSettled": False,
                       "error": {"message": "The prompt reached its cost cap."}})
            if switched:
                # Keep the new turn active long enough to observe the notice
                # before the pane's next completion replaces it.
                time.sleep(3)
            self.send({"type": "agent_end", "isTerminal": True, "messages": [background]})

    def finish(self, user, reply, *, announce_retry=False, queued=()):
        self.emit_reply(reply)
        if announce_retry:
            self.send({"type": "subagent_lifecycle", "payload": self.retry_worker()})
        self.send({"type": "agent_end", "isTerminal": True, "messages": [user, *queued, reply]})
        prompt_id, self.prompt_id = self.prompt_id, None
        if self.modern and prompt_id is not None:
            status = "aborted" if reply.get("stopReason") == "aborted" else "completed"
            self.send({"type": "prompt_result", "id": prompt_id,
                       "status": status, "agentInvoked": True, "sessionSettled": True})

    def abort(self, request):
        self.yielded = False
        self.answer(request)
        with self.output:
            if self.held_turn is None:
                return
            user, self.held_turn = self.held_turn, None
            reply = message("assistant", self.clock, "The fixture turn was interrupted.")
            reply["stopReason"] = "aborted"
            self.finish(user, reply)

    def release_hold(self, user):
        """Finish the held turn once it is released, unless it ended before."""
        release = self.home / HOLD_RELEASE
        while not release.exists():
            time.sleep(0.1)
            if self.held_turn is not user:
                return
        with self.output:
            if self.held_turn is not user:
                return
            self.held_turn = None
            self.finish(user, message("assistant", self.clock, "The held turn finished."))
        # A release ends this turn only: the next one waits for another.
        unlink_fixture_file("HOME", release)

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

    def racing_child_history(self, request):
        def emit(event):
            self.send({"type": "subagent_event", "payload": {"id": HISTORY_CHILD, "event": event}})

        earlier = message("user", 10, HISTORY_TASK)
        saved = message("assistant", 11, "The records match the source. No corrections needed.")
        saved["completedAt"] = 12
        start = {"role": "assistant", "timestamp": 11, "content": []}
        partial = {**start, "content": [{"type": "text", "text": "The records match"}]}
        emit({"type": "message_start", "message": start})
        emit({"type": "message_update", "message": partial, "assistantMessageEvent": {
            "type": "text_delta", "contentIndex": 0, "delta": "The records match", "partial": partial,
        }})
        self.answer(request, {"messages": [earlier, saved]})
        emit({"type": "message_end", "message": saved})
        emit({"type": "agent_end", "isTerminal": True, "messages": [earlier, saved]})
        self.send({"type": "subagent_lifecycle", "payload": {
            "id": HISTORY_CHILD, "agent": "task", "description": "History worker",
            "task": HISTORY_TASK, "status": "completed",
        }})

    def roster_race(self, request):
        if self.roster_sent:
            self.answer(request, {"subagents": []})
            return
        self.roster_sent = True
        worker = {"id": ROSTER_CHILD, "agent": "task", "description": "Records worker",
                  "task": ROSTER_TASK}
        self.send({"type": "subagent_lifecycle", "payload": {
            **worker, "status": "started", "detached": True,
        }})
        snapshot = {**worker, "status": "running"}
        self.send({"type": "subagent_lifecycle", "payload": {
            **worker, "status": "completed", "detached": True,
        }})
        self.answer(request, {"subagents": [snapshot]})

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
            self.answer(request, {"commands": [{
                "name": EXTENSION_COMMAND, "source": "extension",
                "description": "Wait for the offline extension's result",
            }, *({"name": name, "source": source} for name, source in ASYNC_COMMANDS.items())]})
        elif kind == "get_session_stats":
            self.answer(request, {"tokens": {"input": self.input_tokens, "output": self.output_tokens}})
        elif kind == "get_messages_page":
            self.history_page(request)
            # History is requested only after the app accepts the new session.
            # An older get_state can still be queued when the switch occurs.
            if self.switched_prompt is not None:
                prompt, self.switched_prompt = self.switched_prompt, None
                self.background_reply(prompt, None, switched=True)
        elif kind == "get_subagents":
            if self.large_history or self.history_retry:
                self.answer(request, {"subagents": []})
                return
            if self.stale_roster:
                self.roster_race(request)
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
            if request.get("subagentId") == HISTORY_CHILD:
                self.racing_child_history(request)
                return
            if request.get("subagentId") in DELEGATED:
                self.answer(request, {"messages": [
                    message("user", 10, DELEGATED[request["subagentId"]]),
                    message("assistant", 11, "Checked."),
                ]})
                return
            if self.stale_roster and request.get("subagentId") == ROSTER_CHILD:
                self.answer(request, {"messages": [
                    message("user", 10, ROSTER_TASK),
                    message("assistant", 11, "The saved records match."),
                ]})
                return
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
    config = home / ".config"
    peer = Peer(session, (config / "fixture-omp-large-history").is_file(),
                (config / "fixture-omp-stale-roster").is_file(),
                (config / "fixture-omp-same-timestamp").is_file(),
                (config / "fixture-omp-history-retry").is_file(),
                (config / "fixture-omp-compacted").is_file(), home)
    log = home / FRAMES_LOG
    log = log if log.is_file() else None

    def record(line):
        if log is not None:
            with open_fixture_write("HOME", log, "a") as frames:
                frames.write(line + "\n")

    record(json.dumps({"arguments": arguments}))
    peer.send({"type": "ready"})
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        record(line)
        try:
            request = json.loads(line)
        except json.JSONDecodeError:
            continue
        if isinstance(request, dict):
            peer.handle(request)


if __name__ == "__main__":
    main(sys.argv[1:])
