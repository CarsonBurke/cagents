#!/usr/bin/env python3
"""Offline Codex peer that plays one turn of tool and event items.

Each prompt to the fixture's thread starts a turn that streams an MCP call, a
dynamic and a function tool, collaboration calls, a pause, a hook prompt,
image generation, a context compaction and a turn diff, first as started and
then, after a short pause, as completed. It exists to check how each item
reads in the native transcript, running and settled.

Set CAGENTS_TOOL_ROWS_NEVER_CONFIRM_INTERRUPT=1 to acknowledge interruptions
without completing either the interrupted turn or its delayed successful script.
Set CAGENTS_TOOL_ROWS_NEVER_CONFIRM_CLOSE=1 to keep a WebSocket connection open
after a close frame until its peer disconnects, without changing turn settlement.
Set CAGENTS_TOOL_ROWS_HISTORY="COUNT BYTES" to open the thread's first turn
with COUNT earlier messages of about BYTES each, a long-running conversation.

Requires a private CAGENTS_TOOL_ROWS_FIXTURE_ROOT and CODEX_HOME beneath it,
and a private XDG_RUNTIME_DIR. Launch it through the ordinary development
runner as the isolated Codex executable. It models the app-server protocol
only: no provider, credentials, network service or tool is contacted.

With CODEX_HOME/fixture-web-rows present, each prompt instead plays one
webSearch item with synthetic results. This isolates the native web-search
row without collaboration activity or unrelated tool/event rows.
CODEX_HOME/fixture-row-diagnostics instead emits a failed root turn with a
short, synthetic original diagnostic for the native Details/Copy controls.
An existing CODEX_HOME/fixture-turn-audit.json opts into a bounded record of
accepted turn model/effort fields, without recording the prompt or other input.
CODEX_HOME/fixture-account-email names the login that home's account check
reports, so two linked homes read as two accounts. With
CODEX_HOME/fixture-account-key present, that home uses an API key instead: its
account has no name and no plan limits. With
CODEX_HOME/fixture-rollouts present, starting the thread writes a minimal
rollout for it under CODEX_HOME/sessions, as Codex keeps one; a peer asked to
resume a thread it doesn't know adopts it when its own home has that rollout,
as after an account switch copied it there, and replays the prompts and answers
recorded in it. Without one the thread was never
used, and the resume, a read and its goal are refused in Codex's own words. The
home that played the thread also keeps its last finished turn beside the
rollout, which the peer that next resumes the thread there replays, as Codex
replays a rollout: a conversation whose server died with its daemon comes back
with what it had said. With
CODEX_HOME/fixture-thread-history also present, it keeps and serves the
thread's every finished turn, newest first, rather than only the last. What a
turn starts with (model, effort and permissions) is recorded in that rollout as
it starts, unless CODEX_HOME/fixture-settings-unrecorded is present. Each
finished turn is also appended to that rollout as Codex records it: the prompt
and answer, an apply_patch call for each fileChange item, and the turn's
command and file-change items, so a reader of the rollout alone, such as a
finished automation run's history, sees the turn and its edits.
With CODEX_HOME/fixture-plan present, the ordinary turn also publishes a plan
with one step done, one in progress and one pending, and finishes it before
completing. The file may hold whole seconds for the turn to stay working,
instead of the usual pause, so a slow capture still finds it running.
CODEX_HOME/fixture-turn-start-delay may hold seconds, up to 30, to hold each
turn/start response and the turn's notifications, so a prompt can be seen
accepted before its turn has begun. A steer of the active turn is accepted.
While CODEX_HOME/fixture-hold-thread-resume is present, and for at most 30
seconds, a server reads each thread/resume, appends its thread to that file and
leaves it unanswered, as Codex does while it reads a long conversation.
With CODEX_HOME/fixture-adopted-idle present, the first attachment sees an
active turn in history. The server then reports idle without a turn receipt.
With CODEX_HOME/fixture-user-items present, each prompt and steer is reported
as a userMessage item of its turn, as Codex reports them. With
CODEX_HOME/fixture-unread-steers also present, a steer is accepted but not
reported, as Codex takes one in only after the step under way; a turn stopped
meanwhile never has it.
With CODEX_HOME/fixture-rate-limits-update.json present, a normal turn also
reports its contents as the params of an account/rateLimits/updated event.
With CODEX_HOME/fixture-signed-out present, the home's login is revoked: its
account and usage reads say so, and a turn fails with Codex's words for it.
With CODEX_HOME/fixture-enforce-usage present, a turn fails with Codex's
usageLimitExceeded error when fixture-rate-limits.json denies ordinary usage.
CODEX_HOME/fixture-rate-limits-delay may hold seconds, up to 30, to slow
only the account probe's stdio usage reply. An existing fixture-rate-limits-audit
receives one line per stdio usage request, before any delay.
With CODEX_HOME/fixture-turn.json present, the thread takes its "name" and
each prompt instead plays that file's "items", completed app-server items such
as commandExecution and fileChange, then answers with its "answer" text, with
no child or other rows, so a capture can show an ordinary Codex turn.
An optional "threadId" UUID gives that conversation the same ID across captures.
A thread that CODEX_HOME/session_index.jsonl names, as Codex keeps the names
given to its threads, has that name instead, with or without fixture-turn.json.
An optional "running" object keeps the turn working instead: its items are
reported completed at once, then its "plan" steps ({"step", "status"}), if
any, and its own "items" as started, and the turn holds for its "seconds"
(at most 3600) before they complete and it answers, so a capture shows an
agent mid-task, such as a test run still going. Its optional "thinking" text
streams word by word across those seconds, as a reasoning summary does: an item
started empty, a delta for each word, then the whole item.
An optional "failure" object ends the turn with its "message" as the error
instead of an answer, after its "retries" attempts (at most 10) to reconnect,
as Codex does when its service refuses every one.
CODEX_HOME/fixture-permissions.json may hold the "approvalPolicy" and
"sandbox" a started or resumed thread reports, such as on-request with
{"type": "dangerFullAccess"}, instead of on-request in a read-only sandbox.
A choice made since with thread/settings/update, or named by a resume, is
reported instead of either, by later servers too with
CODEX_HOME/fixture-rollouts, unless the file's "forgetsPermissions" is true:
only the server that took the choice has it then. A resume that names an
approvalPolicy or sandbox gets that, unless the file's "ignoresResume" is true.
A workspace-write sandbox takes what it allows from the resume's
config.sandbox_workspace_write, and what that leaves out from the file's own
"sandbox_workspace_write", as from the account's config.toml. As Codex does, a
resume that has any of those settings but names no sandbox gives up the one the
thread was saved with for the one config.toml names, or read-only. With
CODEX_HOME/fixture-forgets-sandbox present, every resume that names none does,
as in Codex 0.157.1.
A mode set with thread/settings/update that names "permissions" instead of a
sandbox puts the thread in that profile, a workspace-write sandbox with the
account's own rules. Either setting may also be set alone, and the other stays.
CODEX_HOME/fixture-mode-updates may say that the server leaves each of those
"unanswered", or that it has them "refused", or "refused late", some time after
the thread was opened. None of these changes the mode.
Optional "tokenUsage" publishes the turn's prompt and context counts in the
app-server's thread/tokenUsage/updated notification.
CODEX_HOME/fixture-turn-access may name "turn" or "child" to have a read-only
turn ask for network access. Once allowed, that turn stays open until stopped.
For "child", Quinn keeps working after the parent answers. A later prompt
starts an independent parent turn without a second request.
With CODEX_HOME/fixture-elicitation.json present, each prompt instead asks
the client that file's MCP form, its "message" and "requestedSchema", as
Codex relays an MCP server's elicitation, and the turn answers with the reply
once the client gives it. An optional "serverName" and "_meta" go with it, as
Codex sends them to ask whether an MCP tool may run.
With CODEX_HOME/fixture-unnamed-child present, the collaboration calls and the
thread listing report the child without a nickname, as Codex can before it has
named one; only the child's own thread read reports it as Quinn.
With CODEX_HOME/fixture-multi-agent-v2 present, each prompt instead plays a
turn of Codex's second multi-agent version, as Codex 0.172 sends one: it
starts two subagents, Arendt and Hume, each announced only by a
subAgentActivity item, with no thread/started and no collaboration call naming
them, waits for both to report, then answers. The thread listing names each
child, with its agent path, once its turn has started.
With CODEX_HOME/fixture-running-child-past-window present, thread/list exposes
33 active children, with the oldest on the second page. Their turns stay open.
With CODEX_HOME/fixture-exit.json present, the socket server ends once a
turn has begun, as Codex does when it crashes: it prints the file's "stderr"
text and exits with its "status".
With CODEX_HOME/fixture-command-pid present, the socket server starts one
sleeping command and writes its PID there for the native memory-stop fixture.
With CODEX_HOME/fixture-many-settled-children present, the conversation opens
as a new server reopens one whose only turn started 100 children, all long
settled: its history names each, and thread/list reports them as notLoaded,
newest first in pages of 32. Reading one finds it idle; Task 4's turn was cut
off, so its history has it interrupted.
With CODEX_HOME/fixture-goals present, the thread takes a goal through
thread/goal/set, get and clear, as Codex does; without it those calls are
unknown, as to an older Codex. A thread idle with an active goal starts its
next turn by itself, after an interrupt too, and GOAL_TURNS finished turns
complete the goal. Resuming the thread reports the goal, or that there is none.
A new server answers these calls for a saved thread before it is resumed, and
starts no turn for its goal until then.
With CODEX_HOME/fixture-goal-audit present, each thread/goal/set, thread/resume
and thread/settings/update appends its name there, with the status, sandbox or
profile that it asks for.
With CODEX_HOME/fixture-queue.json present, an array, thread/queue/add and
delete change it and thread/queue/list reads it. As Codex does, a server that
resumes a thread runs what is still queued: that is moved to
CODEX_HOME/fixture-queue-ran.json.
A thread/settings/update of the model and effort alone is taken for the turns
after the running one, and reported when it changes them; null keeps what is set.
With CODEX_HOME/fixture-deprecated-settings present, each thread/start and
thread/resume is followed by the deprecation notice Codex 0.177 gives where
config.toml still sets `[features].multi_agent`, by a configWarning, and by a
plain warning of a setting it ignores, as Codex repeats all three at every
thread it starts or resumes.
"""

import sys
from pathlib import Path

sys.dont_write_bytecode = True
for _fixture_parent in Path(__file__).resolve().parents:
    if (_fixture_parent / "scripts/fixture_home.py").is_file():
        sys.path.insert(0, str(_fixture_parent / "scripts"))
        break
from fixture_home import (
    atomic_fixture_write,
    open_fixture_write,
    require_fixture_home,
    require_fixture_write_target,
    unlink_fixture_file,
)

import copy
import fcntl
import importlib.util
import json
import os
import socket
import subprocess
import threading
import time
import uuid

sys.dont_write_bytecode = True
_source = Path(__file__).with_name("terminal-escape-codex.py")
_spec = importlib.util.spec_from_file_location("codex_fixture_transport", _source)
transport = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(transport)

PAUSE = float(os.environ.get("CAGENTS_TOOL_ROWS_PAUSE", "6"))
# The turns a goal takes, few enough that no scene is left running.
GOAL_TURNS = 2
# Codex's sandboxes, as a configuration spells them and as its app server does.
SANDBOXES = {"read-only": "readOnly", "workspace-write": "workspaceWrite",
             "danger-full-access": "dangerFullAccess"}
# Codex refuses a method it doesn't know by naming each one it does, some
# kilobytes of them.
KNOWN_METHODS = ", ".join(f"`fixture/method/{index}`" for index in range(200))
SIGNED_OUT = ("Your access token could not be refreshed because your refresh token was revoked. "
              "Please log out and sign in again.")


def signed_out(codex_home):
    """Whether the home's login is gone, as the provider revoking it leaves it."""
    return (Path(codex_home) / "fixture-signed-out").is_file()


def long_history():
    """The earlier messages CAGENTS_TOOL_ROWS_HISTORY asks for, if any."""
    setting = os.environ.get("CAGENTS_TOOL_ROWS_HISTORY")
    if not setting:
        return []
    count, size = map(int, setting.split())
    phrase = "Reviewed the failing step, its logs and the last good run. "
    text = (phrase * (size // len(phrase) + 1))[:size]
    return [{"id": f"history-{at}", "type": "agentMessage", "text": f"Step {at}: {text}", "phase": None}
            for at in range(count)]


def unnamed(item):
    """A collaboration call that reports its children without a nickname."""
    if item is None or "agentsStates" not in item:
        return item
    return {**item, "agentsStates": {child: {**state, "agentNickname": None}
                                     for child, state in item["agentsStates"].items()}}


def items(child):
    """Each item as it starts, and as it completes."""
    mcp = {"type": "mcpToolCall", "server": "codex_apps", "tool": "linear_get_issue",
           "appContext": {"connectorId": "linear", "appName": "Linear",
                          "actionName": "get_issue"},
           "arguments": {"id": "ENG-42"}}
    failed_mcp = {"type": "mcpToolCall", "server": "docs", "tool": "search_pages",
                  "arguments": None}
    collab = {"type": "collabAgentToolCall", "senderThreadId": "", "receiverThreadIds": [child],
              "agentsStates": {child: {"status": "running", "agentNickname": "Quinn"}}}
    settled_collab = {**collab, "agentsStates": {
        child: {"status": "completed", "agentNickname": "Quinn"}}}
    return [
        ({**mcp, "id": "mcp", "status": "inProgress"},
         {**mcp, "id": "mcp", "status": "completed",
          "result": {"content": [{"type": "text", "text": "ENG-42: Tool rows say Called"},
                                 {"type": "text", "text": "Status: In progress"}],
                     "structuredContent": None}}),
        ({**failed_mcp, "id": "mcp-failed", "status": "inProgress"},
         {**failed_mcp, "id": "mcp-failed", "status": "failed",
          "error": {"message": "The docs connector is not authorized."}}),
        ({"id": "dynamic", "type": "dynamicToolCall", "tool": "lookup_symbol",
          "arguments": {"symbol": "hover::view"}, "status": "inProgress"},
         {"id": "dynamic", "type": "dynamicToolCall", "tool": "lookup_symbol",
          "arguments": {"symbol": "hover::view"}, "status": "completed", "success": True,
          "contentItems": [{"type": "inputText", "text": "src/app/chat_ui/hover.rs:39"}]}),
        (None,
         {"id": "function", "type": "functionCallOutput", "name": "read_notes",
          "output": "Notes: keep the copy control beside the header."}),
        ({**collab, "id": "message", "tool": "sendMessage", "prompt": "Check the docs too.",
          "status": "inProgress"},
         {**settled_collab, "id": "message", "tool": "sendMessage", "prompt": "Check the docs too.",
          "status": "completed"}),
        ({**collab, "id": "interrupt", "tool": "interruptAgent", "status": "inProgress"},
         {**settled_collab, "id": "interrupt", "tool": "interruptAgent", "status": "interrupted"}),
        ({"id": "sleep", "type": "sleep", "durationMs": 30_000},
         {"id": "sleep", "type": "sleep", "durationMs": 30_000}),
        (None,
         {"id": "hook", "type": "hookPrompt", "fragments": [
             {"hookRunId": "run-1", "text": "Follow the repository style guide."},
             {"hookRunId": "run-2", "text": "Run the narrow tests before finishing."}]}),
        ({"id": "image", "type": "imageGeneration", "status": "inProgress",
          "inputImages": [], "revisedPrompt": "A fox reading tool rows"},
         {"id": "image", "type": "imageGeneration", "status": "failed", "inputImages": [],
          "revisedPrompt": "A fox reading tool rows",
          "failure": {"type": "usageLimitExceeded", "limitId": "images"}}),
        ({"id": "compact", "type": "contextCompaction"},
         {"id": "compact", "type": "contextCompaction"}),
        # A file moved and edited in one patch: Codex keys it by the path it
        # read and names where it went.
        (None,
         {"id": "rename", "type": "fileChange", "status": "completed", "changes": [
             {"path": "src/load.rs", "kind": {"type": "update", "move_path": "src/settings/load.rs"},
              "diff": "@@ -1,3 +1,3 @@\n use super::Settings;\n-use crate::load::parse;\n+use crate::settings::parse;\n \n"}]}),
    ]


# The subagents a turn of the second multi-agent version starts: each one's
# nickname, agent path and report.
V2_CHILDREN = (("Arendt", "/root/review_tool_rows", "Reviewed the tool rows: each row names its tool and target."),
               ("Hume", "/root/check_docs_links", "Checked the docs links: every link resolves."))
# Arendt's answer to the conversation's follow-up message.
V2_FOLLOWUP_REPORT = "Rechecked the interrupt row: it now reads as stopped, not failed."


def web_items():
    """The dedicated app-server web-search item, with opaque result records."""
    query = "temporary probe permission precedence and cleanup receipts with a deliberately long search query"
    item = {"id": "fixture-web-search", "type": "webSearch", "query": query}
    return [({**item, "results": []}, {**item, "results": [
        {"title": "Fixture permission reference with a long descriptive title",
         "url": "https://example.test/fixture/permissions/temporary-probe-cleanup-policy",
         "snippet": "Recorded evidence: remove each temporary probe before final verification."},
        {"title": "Fixture cleanup receipt schema",
         "url": "https://example.test/fixture/receipts/schema",
         "snippet": "Synthetic schema: the receipt records probe creation, removal and the final permission."},
    ]})]


def scripted_turn(codex_home):
    """The ordinary turn CODEX_HOME/fixture-turn.json describes, if any."""
    path = Path(codex_home) / "fixture-turn.json"
    if not path.is_file():
        return None
    turn = json.loads(path.read_text())
    if not (isinstance(turn.get("name"), str) and isinstance(turn.get("answer"), str)
            and isinstance(turn.get("items"), list)
            and all(isinstance(item, dict) and item.get("id") and item.get("type")
                    for item in turn["items"])):
        raise ValueError('fixture-turn.json needs a "name", an "answer" and "items" with ids and types')
    running = turn.get("running")
    if running is not None and not (
            isinstance(running, dict) and isinstance(running.get("items"), list)
            and all(isinstance(item, dict) and item.get("id") and item.get("type")
                    for item in running["items"])
            and isinstance(running.get("seconds"), (int, float)) and 0 <= running["seconds"] <= 3600
            and all(isinstance(step, dict) and isinstance(step.get("step"), str)
                    and step.get("status") in ("pending", "in_progress", "completed")
                    for step in running.get("plan", []))
            and isinstance(running.get("thinking", ""), str)):
        raise ValueError('fixture-turn.json\'s "running" needs "items" with ids and types, "seconds" '
                         'from 0 to 3600, "plan" steps with a "step" and a status, and "thinking" as text')
    failure = turn.get("failure")
    if failure is not None and not (
            running is None and isinstance(failure, dict) and isinstance(failure.get("message"), str)
            and isinstance(failure.get("retries", 0), int) and 0 <= failure.get("retries", 0) <= 10):
        raise ValueError('fixture-turn.json\'s "failure" needs a "message", and "retries" from 0 to 10, '
                         'without "running"')
    return turn


def elicitation(codex_home):
    """The MCP form CODEX_HOME/fixture-elicitation.json asks, if any."""
    path = Path(codex_home) / "fixture-elicitation.json"
    if not path.is_file():
        return None
    form = json.loads(path.read_text())
    if not (isinstance(form.get("message"), str) and isinstance(form.get("requestedSchema"), dict)):
        raise ValueError('fixture-elicitation.json needs a "message" and a "requestedSchema" object')
    asked = {"message": form["message"], "requestedSchema": form["requestedSchema"]}
    for optional in ("serverName", "_meta"):
        if optional in form:
            asked[optional] = form[optional]
    return asked


def echoes(codex_home):
    """Whether this home's peer reports each prompt and steer as a userMessage
    item of its turn, as Codex does."""
    return (Path(codex_home) / "fixture-user-items").is_file()


def user_message(params):
    """What a prompt or steer carries as Codex records it: under the ID its
    sender gave it, if any."""
    message = {"type": "userMessage", "content": params.get("input", [])}
    if "clientUserMessageId" in params:
        message["clientId"] = params["clientUserMessageId"]
    return message


def rollout(codex_home, thread):
    """The rollout Codex keeps for `thread` under this home, if any."""
    sessions = Path(codex_home) / "sessions"
    pattern = f"*/*/*/rollout-*-{thread}.jsonl"
    path = next(iter(sorted(sessions.glob(pattern))), None)
    if path is None:
        path = next(iter(sorted(sessions.glob(pattern + ".zst"))), None)
    if path is not None:
        require_fixture_home("CODEX_HOME", path)
    return path


def saved_name(codex_home, thread):
    """The name `thread` was last given in this home's session index, if any."""
    path = Path(codex_home) / "session_index.jsonl"
    if not path.is_file():
        return None
    name = None
    for line in require_fixture_home("CODEX_HOME", path).read_text().splitlines():
        try:
            entry = json.loads(line)
        except ValueError:
            continue
        if isinstance(entry, dict) and entry.get("id") == thread:
            name = entry.get("thread_name") or name
    return name


def write_rollout(codex_home, thread, cwd):
    """A minimal rollout naming `thread`, where Codex keeps one, so an account
    switch has history to carry to the other account's home."""
    if rollout(codex_home, thread) is not None:
        return
    started = time.localtime()  # Codex dates its rollouts locally.
    directory = Path(codex_home) / "sessions" / time.strftime("%Y/%m/%d", started)
    stamp = time.strftime("%Y-%m-%dT%H:%M:%S", started)
    meta = {"timestamp": stamp, "type": "session_meta", "payload": {
        "id": thread, "timestamp": stamp, "cwd": cwd or str(Path(codex_home).parent),
        "originator": "codex_cli_rs", "cli_version": "0.162.0", "source": "cli",
        "model_provider": "openai"}}
    path = directory / f"rollout-{stamp.replace(':', '-')}-{thread}.jsonl"
    with open_fixture_write("CODEX_HOME", path, "w", permissions=0o600) as rollout_file:
        rollout_file.write(json.dumps(meta, separators=(",", ":")) + "\n")
        os.fchmod(rollout_file.fileno(), 0o600)


def rollout_item(item, cwd):
    """`item`, an app-server turn item, as Codex records it in a rollout's
    item_completed event, or None for one this fixture doesn't record."""
    status = item.get("status", "completed")
    if item["type"] == "fileChange":
        changes = {}
        for change in item.get("changes", []):
            kind = change.get("kind", {})
            recorded = ({"type": kind["type"], "content": change.get("diff", "")}
                        if kind.get("type") in ("add", "delete") else
                        {"type": "update", "unified_diff": change.get("diff", ""),
                         "move_path": kind.get("move_path") and str(Path(cwd, kind["move_path"]))})
            changes[str(Path(cwd, change["path"]))] = recorded
        return {"type": "FileChange", "id": item["id"], "changes": changes, "status": status,
                "stdout": "", "stderr": ""}
    if item["type"] == "commandExecution":
        return {"type": "CommandExecution", "id": item["id"], "command": item.get("command", ""),
                "cwd": item.get("cwd") or cwd, "status": status, "exit_code": item.get("exitCode"),
                "aggregated_output": item.get("aggregatedOutput") or ""}
    return None


def recorded_turns(codex_home, thread):
    """The finished turns `append_turn` recorded in `thread`'s rollout, oldest
    first, with their prompts and answers: what a home knows of a thread whose
    rollout was copied there from another account's."""
    path = rollout(codex_home, thread)
    if path is None or path.suffix != ".jsonl":
        return []
    turns, turn = [], None
    for line in path.read_text().splitlines():
        entry = json.loads(line)
        payload = entry.get("payload", {})
        kind = payload.get("type")
        if kind == "task_started":
            turn = {"id": payload["turn_id"], "status": "completed", "items": []}
        elif turn is None:
            continue
        elif kind == "message":
            text = "".join(part.get("text", "") for part in payload["content"])
            identifier = f"{turn['id']}-{len(turn['items'])}"
            turn["items"].append(
                {"id": identifier, "type": "userMessage", "content": [{"type": "text", "text": text}]}
                if payload["role"] == "user" else
                {"id": identifier, "type": "agentMessage", "text": text, "phase": None})
        elif kind == "task_complete":
            turns.append(turn)
            turn = None
    return turns


def record_settings(codex_home, thread, turn, model, reasoning, permissions):
    """Record what `turn` of `thread` starts with, and that the thread has it,
    as Codex does: all that says so once the thread's server is gone."""
    path = rollout(codex_home, thread)
    if path is None or path.suffix != ".jsonl":
        return
    path = require_fixture_write_target("CODEX_HOME", path)
    with open(path) as existing:
        cwd = json.loads(existing.readline())["payload"]["cwd"]
    sandbox = permissions.get("sandbox", {"type": "readOnly"})
    if sandbox["type"] == "dangerFullAccess":
        profile = {"type": "disabled"}
    else:
        entries = [{"path": {"type": "special", "value": {"kind": "root"}}, "access": "read"}]
        if sandbox["type"] == "workspaceWrite":
            entries += [{"path": {"type": "path", "path": writable}, "access": "write"}
                        for writable in (cwd, *sandbox.get("writableRoots", []))]
        profile = {"type": "managed",
                   "network": "enabled" if sandbox.get("networkAccess") else "restricted",
                   "file_system": {"type": "restricted", "entries": entries}}
    settings = {"approval_policy": permissions.get("approvalPolicy", "on-request"),
                "approvals_reviewer": permissions.get("approvalsReviewer", "user"),
                "permission_profile": profile, "cwd": cwd, "model": model}
    if permissions.get("activePermissionProfile"):
        settings["active_permission_profile"] = permissions["activePermissionProfile"]
    stamp = time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime())
    records = (("turn_context", {**settings, "turn_id": turn, "effort": reasoning}),
               ("event_msg", {"type": "thread_settings_applied", "thread_id": thread,
                              "thread_settings": {**settings, "reasoning_effort": reasoning}}))
    with open_fixture_write("CODEX_HOME", path, "a") as history:
        history.write("".join(
            json.dumps({"timestamp": stamp, "type": kind, "payload": payload},
                       separators=(",", ":")) + "\n" for kind, payload in records))


def append_turn(codex_home, thread, turn, prompt):
    """Append finished `turn` to `thread`'s rollout as Codex records one."""
    path = rollout(codex_home, thread)
    if path is None or path.suffix != ".jsonl":
        return
    path = require_fixture_write_target("CODEX_HOME", path)
    with open(path) as existing:
        cwd = json.loads(existing.readline())["payload"]["cwd"]
    stamp = time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime())

    def record(kind, payload):
        return json.dumps({"timestamp": stamp, "type": kind, "payload": payload},
                          separators=(",", ":")) + "\n"

    def message(role, text):
        return record("response_item", {"type": "message", "role": role, "content": [
            {"type": "input_text" if role == "user" else "output_text", "text": text}]})

    lines = [record("event_msg", {"type": "task_started", "turn_id": turn["id"]})]
    if prompt:
        lines.append(message("user", prompt))
    for item in turn["items"]:
        if item["type"] == "agentMessage":
            lines.append(message("assistant", item.get("text", "")))
            continue
        recorded = rollout_item(item, cwd)
        if recorded is None:
            continue
        if item["type"] == "fileChange":
            lines.append(record("response_item", {"type": "custom_tool_call", "call_id": item["id"],
                                                  "name": "apply_patch", "input": "*** Begin Patch"}))
        lines.append(record("event_msg", {"type": "item_completed", "turn_id": turn["id"],
                                          "item": recorded}))
    lines.append(record("event_msg", {"type": "task_complete", "turn_id": turn["id"]}))
    with open_fixture_write("CODEX_HOME", path, "a") as history:
        history.write("".join(lines))


def fail_handoff_on_close(codex_home, thread):
    """Append the final rollout entry and race the staged alternate copy."""
    home = Path(codex_home)
    marker = home / "fixture-fail-handoff-on-close"
    if not marker.is_file():
        return
    path = rollout(home, thread)
    if path is None:
        return
    alternate = require_fixture_home("alternate Codex home", home.parent / "alt-codex")
    destination = alternate / path.relative_to(home)
    destination = require_fixture_write_target("alternate Codex home", destination)
    if not destination.parent.is_dir():
        return
    path = require_fixture_write_target("CODEX_HOME", path)
    unlink_fixture_file("CODEX_HOME", marker)
    with open_fixture_write("CODEX_HOME", path, "a") as history:
        history.write('{"type":"fixture_shutdown"}\n')
    with open_fixture_write("alternate Codex home", destination, "w") as history:
        history.write('{"fixture_conflict":true}\n')


def workspace_sandbox(allowed):
    """The sandbox Codex reports for `allowed`, a sandbox_workspace_write table."""
    return {"type": "workspaceWrite", "writableRoots": allowed.get("writable_roots", []),
            "networkAccess": allowed.get("network_access", False),
            "excludeTmpdirEnvVar": allowed.get("exclude_tmpdir_env_var", False),
            "excludeSlashTmp": allowed.get("exclude_slash_tmp", False)}


def deprecated_settings_notices(codex_home, thread):
    """What Codex says of settings in config.toml at each thread it starts or
    resumes: a deprecated feature it still honours, and two it ignored."""
    return [
        {"method": "deprecationNotice", "params": {
            "summary": "`[features].multi_agent` is deprecated. It still controls the V1 fallback. "
                       "`[agents].enabled = false` disables subagent tools even when the model selects "
                       "a subagent version, unless `[features].multi_agent_v2` is enabled.",
            "details": None}},
        {"method": "configWarning", "params": {
            "summary": "Ignored unknown value for model_reasoning_effort",
            "details": "Expected one of: minimal, low, medium, high",
            "path": str(Path(codex_home) / "config.toml"), "range": None}},
        {"method": "warning", "params": {
            "threadId": thread,
            "message": "`[features.guardianv2].async_classifier_mode` is deprecated and ignored"}},
    ]


def resumed_sandbox(params, configured):
    """The sandbox a thread/resume names, with what its config leaves out from
    `configured`, the account's own table."""
    kind = SANDBOXES[params["sandbox"]]
    if kind != "workspaceWrite":
        return {"type": kind}
    return workspace_sandbox({**configured, **params.get("config", {}).get("sandbox_workspace_write", {})})


def forgets_permissions(codex_home):
    path = Path(codex_home) / "fixture-permissions.json"
    return path.is_file() and json.loads(path.read_text()).get("forgetsPermissions", False)


def saved_state_path(codex_home, thread):
    path = rollout(codex_home, thread)
    return path and path.with_name(f"turn-{thread}.json")


def save_state(codex_home, state):
    """What the thread had finished saying, beside its rollout, for the peer
    that next resumes it in this home."""
    path = saved_state_path(codex_home, state["thread"])
    if path is None:
        return
    with atomic_fixture_write("CODEX_HOME", path) as pending:
        json.dump(state, pending, separators=(",", ":"))


def saved_state(codex_home, thread):
    """The state `save_state` kept for `thread`, settled: the server that
    played it is gone, and so is whatever it was still running."""
    path = saved_state_path(codex_home, thread)
    try:
        state = json.loads(require_fixture_home("CODEX_HOME", path).read_text()) if path else None
    except (OSError, ValueError):
        return None
    if not isinstance(state, dict) or state.get("thread") != thread:
        return None
    for turn in ("latest", "child_latest", "second_latest"):
        if state.get(turn) and state[turn]["status"] == "inProgress":
            state[turn]["status"] = "interrupted"
    state["interrupting"] = []
    if forgets_permissions(codex_home):
        state["permissions"] = {}
    return state


class Scenario:
    def __init__(self):
        self.thread, self.child = str(uuid.uuid4()), str(uuid.uuid4())
        # The second subagent of a multi-agent v2 turn.
        self.second = str(uuid.uuid4())
        self.second_latest = None
        # Whether the home asks for the second multi-agent version's turn.
        self.v2 = False
        # With fixture-nested-child, a subagent the child spawned in an
        # earlier session: listed, never live, and read only through its parent.
        self.grandchild = str(uuid.uuid4())
        # Threads this server process has loaded. Like Codex, it lists any
        # other as notLoaded and resumes a nested child only through a loaded
        # parent.
        self.loaded = set()
        self.latest = None
        # The main thread's finished turns before its latest, oldest first,
        # which CODEX_HOME/fixture-thread-history has a resumed thread serve.
        self.earlier = []
        self.child_latest = None
        # Each subagent's turns, oldest first, as its thread/turns/list serves
        # them. Only this process's playback adds to them.
        self.child_turns = {}
        # The home of the last request, where a finished turn is kept.
        self.home = None
        # Each main-thread turn's prompt, for the rollout it is appended to.
        self.prompts = {}
        self.model = "fixture-mini"
        self.reasoning = None
        # The approval policy and sandbox chosen for the thread, once any is.
        self.permissions = {}
        self.name = "Offline tool rows"
        self.never_confirm_interrupt = os.environ.get("CAGENTS_TOOL_ROWS_NEVER_CONFIRM_INTERRUPT") == "1"
        self.never_confirm_close = os.environ.get("CAGENTS_TOOL_ROWS_NEVER_CONFIRM_CLOSE") == "1"
        # Replayed once, by the thread's first turn.
        self.history = long_history()
        self.interrupting = set()
        # The server request a turn is waiting on, until answered or stopped.
        self.asking = None
        # The main thread's goal, as thread/goal/get gives it, the turns it
        # has finished and the one it began last.
        self.goal = None
        self.goal_turns = 0
        # A saved thread whose goal was asked for before the thread is resumed.
        self.unresumed = False
        self.goal_turn = None
        self._generation = 0
        self._generations = {}
        self._published = set()
        self._changed = threading.Condition()

    def _advance(self, thread):
        self._generation += 1
        self._generations[thread] = self._generation
        self._published = {entry for entry in self._published if entry[0] != thread}
        with self._changed:
            self._changed.notify_all()

    def state(self):
        with self._changed:
            return copy.deepcopy({"thread": self.thread, "child": self.child,
                                  "grandchild": self.grandchild,
                                  "second": self.second, "second_latest": self.second_latest,
                                  "latest": self.latest, "child_latest": self.child_latest,
                                  "child_turns": self.child_turns, "earlier": self.earlier,
                                  "model": self.model, "reasoning": self.reasoning,
                                  "permissions": self.permissions,
                                  "goal": self.goal, "goal_turns": self.goal_turns,
                                  "interrupting": sorted(self.interrupting)})

    def restore(self, state):
        """Loading another listener's history invalidates every old playback."""
        with self._changed:
            self._restore(state)

    def _restore(self, state):
        self.thread, self.child = state["thread"], state["child"]
        self.grandchild = state.get("grandchild", self.grandchild)
        self.second = state.get("second", self.second)
        self.second_latest = copy.deepcopy(state.get("second_latest"))
        self.latest = copy.deepcopy(state["latest"])
        self.child_latest = copy.deepcopy(state.get("child_latest"))
        self.child_turns = copy.deepcopy(state.get("child_turns", {}))
        self.earlier = copy.deepcopy(state.get("earlier", []))
        self.model = state.get("model", "fixture-mini")
        self.reasoning = state.get("reasoning")
        self.permissions = copy.deepcopy(state.get("permissions", {}))
        self.goal = copy.deepcopy(state.get("goal"))
        self.goal_turns, self.goal_turn = state.get("goal_turns", 0), None
        self.interrupting = set(map(tuple, state.get("interrupting", ())))
        self.asking = None
        self._generations.clear()
        for thread in self._threads():
            self._advance(thread)

    def _threads(self):
        """The threads whose turns this scenario plays."""
        return (self.thread, self.child, self.second)

    def _latest(self, thread):
        if thread == self.thread:
            return self.latest
        if thread == self.child:
            return self.child_latest
        if thread == self.second:
            return self.second_latest
        return None

    def _store(self, thread, turn):
        if thread != self.thread:
            turns = self.child_turns.setdefault(thread, [])
            known = next((index for index, old in enumerate(turns) if old["id"] == turn["id"]), None)
            if known is None:
                turns.append(copy.deepcopy(turn))
            else:
                turns[known] = copy.deepcopy(turn)
        if thread == self.thread:
            self._set_latest(turn)
        elif thread == self.second:
            self.second_latest = copy.deepcopy(turn)
        else:
            self.child_latest = copy.deepcopy(turn)
        if self.home and self.latest and self.latest["status"] != "inProgress" \
                and (Path(self.home) / "fixture-rollouts").is_file():
            save_state(self.home, self.state())

    def _set_latest(self, turn):
        """`turn` as the main thread's latest, keeping the one it follows
        where CODEX_HOME/fixture-thread-history asks for every turn."""
        if self.latest and self.latest["id"] != turn["id"] and self.home \
                and (Path(self.home) / "fixture-thread-history").is_file():
            self.earlier.append(self.latest)
        self.latest = copy.deepcopy(turn)

    def _main_turns(self, codex_home, latest):
        """The main thread's turns, newest first, as Codex pages them: every
        one with CODEX_HOME/fixture-thread-history, else only the latest."""
        if latest is None:
            return []
        if (Path(codex_home) / "fixture-thread-history").is_file():
            return [latest, *reversed(self.earlier)]
        return [latest]

    @staticmethod
    def _page(turns, asked):
        """As many of `turns`, newest first, as `asked` has room for, after
        the one its cursor names: Codex never sends a whole thread at once."""
        cursor, limit = asked.get("cursor"), asked.get("limit")
        begin = next((at for at, turn in enumerate(turns, 1) if turn["id"] == cursor), 0) if cursor else 0
        page = turns[begin:begin + limit if limit else None]
        more = begin + len(page) < len(turns)
        return {"data": page, "nextCursor": page[-1]["id"] if more else None}

    def _child_state(self, item):
        """A parent tool's history cannot overwrite its child's actual outcome."""
        item = copy.deepcopy(item)
        if self.child_latest:
            status = self.child_latest["status"]
            active = status == "inProgress"
            if self.child in item.get("agentsStates", {}):
                item["agentsStates"][self.child]["status"] = "running" if active else status
        return item

    def metadata(self, thread):
        with self._changed:
            return self._metadata(thread)

    def _metadata(self, thread):
        if thread == self.second or self.v2 and thread == self.child:
            return self._v2_metadata(thread)
        if thread == self.grandchild:
            return {"id": thread, "name": "Nested review", "parentThreadId": self.child,
                    "agentNickname": "Ada",
                    "status": {"type": "idle" if thread in self.loaded else "notLoaded"},
                    "canAcceptDirectInput": False}
        child = thread == self.child
        latest = self.child_latest if child else self.latest
        active = latest and latest["status"] == "inProgress"
        name = "Child review" if child else self.home and saved_name(self.home, thread) or self.name
        return {"id": thread, "name": name,
                "parentThreadId": self.thread if child else None,
                "agentNickname": "Quinn" if child else None,
                "status": {"type": "active" if active
                           else "idle" if not child or thread in self.loaded
                           else "notLoaded"}, "canAcceptDirectInput": not child}

    def _v2_metadata(self, thread):
        """A subagent of the second multi-agent version, as Codex lists one:
        named by its nickname, its agent path in its source."""
        nickname, path, _ = V2_CHILDREN[thread == self.second]
        latest = self._latest(thread)
        active = latest and latest["status"] == "inProgress"
        return {"id": thread, "name": None, "preview": "", "parentThreadId": self.thread,
                "agentNickname": nickname, "agentRole": None,
                "source": {"subAgent": {"thread_spawn": {
                    "parent_thread_id": self.thread, "depth": 1, "agent_path": path,
                    "agent_nickname": nickname, "agent_role": None}}},
                "model": self.model, "reasoningEffort": self.reasoning or "low",
                "status": {"type": "active" if active
                           else "idle" if thread in self.loaded else "notLoaded"},
                "canAcceptDirectInput": False}

    def _record_settings(self, codex_home, turn):
        home = Path(codex_home)
        if ((home / "fixture-rollouts").is_file()
                and not (home / "fixture-settings-unrecorded").exists()):
            permissions = home / "fixture-permissions.json"
            chosen = json.loads(permissions.read_text()) if permissions.is_file() else {}
            record_settings(codex_home, self.thread, turn, self.model, self.reasoning,
                            {**chosen, **self.permissions})

    def observe(self, notification, generations=None):
        """Accept a current frame, updating the history served on reconnection."""
        with self._changed:
            return self._observe(notification, generations)

    def _observe(self, notification, generations):
        method = notification.get("method")
        if method is None:
            return True  # Correlated responses are never cancelled.
        params = notification.get("params", {})
        # Account notifications have no thread ID. This fixture emits them
        # during the parent turn, so they use its playback fence.
        thread = self.thread if method == "account/rateLimits/updated" else params.get("threadId")
        if thread not in self._threads():
            return False
        if generations is not None and generations.get(thread) != self._generations.get(thread):
            return False
        latest = self._latest(thread)
        turn_id = params.get("turnId", params.get("turn", {}).get("id"))
        if turn_id is not None and (latest is None or latest["id"] != turn_id):
            return False
        # An interrupt request fences scripted success immediately. History
        # becomes settled only when its exact interrupted receipt is published.
        interrupted_receipt = (method == "turn/completed"
                               and params["turn"]["status"] == "interrupted")
        if turn_id is not None and (thread, turn_id) in self.interrupting and not interrupted_receipt:
            return False
        if method in ("turn/started", "turn/completed"):
            turn = copy.deepcopy(params["turn"])
            if "itemsView" in turn:
                # A live frame may carry no items; the history this turn
                # becomes is read with its items in full.
                turn["itemsView"] = "full"
            if (method == "turn/started" and latest["status"] != "inProgress"
                    or method == "turn/completed" and latest["status"] != "inProgress"
                    and latest != turn):
                return False
            key = (thread, turn_id, method)
            if key in self._published:
                return False
            if thread == self.thread:
                turn["items"] = [self._child_state(item) for item in turn["items"]]
                if method == "turn/completed":
                    # Messages steered into the turn stay in its record, ahead
                    # of its answer, as Codex keeps them.
                    known = {item["id"] for item in turn["items"]}
                    steered = [copy.deepcopy(item) for item in latest["items"]
                               if item.get("type") == "userMessage" and item["id"] not in known]
                    turn["items"][-1:-1] = steered
            params["turn"] = turn
            self._store(thread, turn)
            self._published.add(key)
            if (method == "turn/completed" and thread == self.thread and self.home
                    and (Path(self.home) / "fixture-rollouts").is_file()):
                append_turn(self.home, thread, turn, self.prompts.pop(turn_id, None))
            if thread == self.child and self.latest:
                self.latest["items"] = [self._child_state(item) for item in self.latest["items"]]
            self._changed.notify_all()
        elif turn_id is not None:
            if latest["status"] != "inProgress":
                return False
            if method in ("item/started", "item/completed"):
                item = self._child_state(params["item"]) if thread == self.thread else params["item"]
                params["item"] = item
                present = next((index for index, old in enumerate(latest["items"])
                                if old["id"] == item["id"]), None)
                if present is None:
                    latest["items"].append(copy.deepcopy(item))
                else:
                    latest["items"][present] = copy.deepcopy(item)
        elif method == "thread/status/changed":
            if not notification.pop("_stale_status", False) and params["status"] != self.metadata(thread)["status"]:
                return False
        return True

    def playback(self, responses):
        with self._changed:
            return {response["params"]["threadId"]: self._generations.get(response["params"]["threadId"])
                    for response in responses if response.get("method") and "threadId" in response.get("params", {})}

    def _pause(self, seconds, generations):
        deadline = time.monotonic() + seconds
        with self._changed:
            while True:
                if not any(self._generations.get(thread) == generation
                           and self._latest(thread) and self._latest(thread)["status"] == "inProgress"
                           for thread, generation in generations.items()):
                    return False
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    return True
                self._changed.wait(remaining)

    def play(self, responses, publish, request_lock, generations):
        """Publish only current frames; stop a cancelled delayed turn promptly."""
        for response in responses:
            if "_sleep" in response:
                if not self._pause(response["_sleep"], generations):
                    return
            elif "_begin" in response:
                # A subagent's next turn within this playback, as the
                # conversation's message starts one: its history opens it
                # without fencing off the playback that plays it.
                with self._changed:
                    if self._generations.get(response["_begin"]) == generations.get(response["_begin"]):
                        self._store(response["_begin"], {"id": response["turn"], "status": "inProgress",
                                                         "items": []})
            else:
                # Fencing, history publication and the wire send share the
                # request lock, so interruption cannot race a late success.
                with request_lock:
                    if self.observe(response, generations):
                        publish(response)

    def notifications(self, turn, starts_child=True, *, pause=PAUSE, web_rows=False, diagnostics=False, plan=None,
                      unnamed_child=False, user=None, script=None):
        starts_child = starts_child and not (web_rows or diagnostics or script)
        def notify(method, **params):
            return {"method": method, "params": {"threadId": self.thread, **params}}
        if diagnostics:
            raw = ("Fixture diagnostic: the local synthetic receipt was rejected.\n"
                   "request-id: fixture-original-diagnostic\n"
                   "Original diagnostic detail: no provider or network was contacted.\n"
                   "Recover by reviewing the recorded receipt; no files changed.")
            return [notify("turn/started", turn={"id": turn, "status": "inProgress", "items": []}),
                    {"_sleep": pause},
                    notify("error", turnId=turn, error={"message": raw}, willRetry=False),
                    notify("turn/completed", turn={"id": turn, "status": "failed", "items": [],
                                                   "error": {"message": raw}})]
        if script and script.get("running"):
            return self.held_notifications(turn, script, notify, user)
        started, completed = [], []
        pairs = (web_items() if web_rows
                 else [(None, item) for item in script["items"]] if script else items(self.child))
        if unnamed_child:
            pairs = [tuple(unnamed(item) for item in pair) for pair in pairs]
        for begin, end in pairs:
            if begin is not None:
                started.append(notify("item/started", turnId=turn, item=begin))
            completed.append(notify("item/completed", turnId=turn, item=end))
        diff = notify("turn/diff/updated", turnId=turn,
                      diff="diff --git a/README.md b/README.md\n@@ -1 +1 @@\n-old\n+new\n")
        quiet = web_rows or script is not None
        history, self.history = self.history, []
        replayed = [notify("item/completed", turnId=turn, item=item) for item in history]
        # The prompt itself, as Codex reports it at the start of its turn.
        echoed = [] if user is None else [{"id": f"{turn}-user", **user}]
        settled = [*history, *echoed, *(end for _, end in pairs)]
        finished = {"id": turn, "status": "completed", "items": settled}
        answer = {"id": "answer", "type": "agentMessage",
                  "text": ("Web references ready." if web_rows else script["answer"] if script
                           else "Done."), "phase": None}
        child_started = [notify("turn/started", threadId=self.child,
                               turn={"id": f"{turn}-child", "status": "inProgress", "items": []})] if starts_child else []
        child_completed = [notify("turn/completed", threadId=self.child,
                                 turn={"id": f"{turn}-child", "status": "completed", "items": []}),
                           notify("thread/status/changed", threadId=self.child, status={"type": "idle"})] if starts_child else []
        def planned(*states):
            steps = ("Read the recorded rows", "Check the running items", "Write the summary")
            return notify("turn/plan/updated", turnId=turn, plan={
                "explanation": "Fixture plan",
                "plan": [{"step": step, "status": state} for step, state in zip(steps, states)]})
        planning = [] if plan is None else [planned("completed", "in_progress", "pending")]
        settling = [] if plan is None else [planned("completed", "completed", "completed")]
        ending = [notify("item/completed", turnId=turn, item=answer),
                  notify("turn/completed", turn={**finished, "items": [*settled, answer]})]
        if script and script.get("failure"):
            message, retries = script["failure"]["message"], script["failure"].get("retries", 0)
            error = {"message": message, "codexErrorInfo": "other", "additionalDetails": None}
            ending = [*(notify("error", turnId=turn, willRetry=True, error={
                          "message": f"Reconnecting... {attempt}/{retries}", "additionalDetails": message})
                        for attempt in range(1, retries + 1)),
                      notify("error", turnId=turn, willRetry=False, error=error),
                      notify("turn/completed", turn={**finished, "status": "failed", "error": error})]
        return [notify("turn/started", turn={"id": turn, "status": "inProgress", "items": []}),
                *planning,
                *replayed,
                *(notify("item/completed", turnId=turn, item=item) for item in echoed),
                *child_started,
                *started, *([] if quiet else [diff]),
                {"_sleep": pause if plan is None else plan}, *completed, *settling,
                # The collaboration calls only render rows. The child needs
                # its own lifecycle receipt, as an actual app-server sends.
                *child_completed,
                *ending]

    def held_notifications(self, turn, script, notify, user):
        """A scripted turn caught mid-task: what it has done so far, its plan
        and the items still running, held for the script's seconds."""
        running = script["running"]
        history, self.history = self.history, []
        echoed = [] if user is None else [{"id": f"{turn}-user", **user}]
        done = [*history, *echoed, *script["items"]]
        live = [{**item, "status": "inProgress"} for item in running["items"]]
        settled = [{**item, "status": "completed"} for item in running["items"]]
        answer = {"id": "answer", "type": "agentMessage", "text": script["answer"], "phase": None}
        plan = running.get("plan", [])
        words = running.get("thinking", "").split()
        held = [{"_sleep": running["seconds"]}]
        thought = []
        if words:
            thinking = {"id": f"{turn}-thought", "type": "reasoning", "summary": [], "content": []}
            thought = [{**thinking, "summary": [" ".join(words)]}]
            held = [notify("item/started", turnId=turn, item=thinking)]
            for index, word in enumerate(words):
                held += [notify("item/reasoning/summaryTextDelta", turnId=turn, itemId=thinking["id"],
                                summaryIndex=0, delta=f" {word}" if index else word),
                         {"_sleep": running["seconds"] / len(words)}]
            held.append(notify("item/completed", turnId=turn, item=thought[0]))
        def planned(steps):
            return notify("turn/plan/updated", turnId=turn, plan={"explanation": None, "plan": steps})
        return [notify("turn/started", turn={"id": turn, "status": "inProgress", "items": []}),
                *(notify("item/completed", turnId=turn, item=item) for item in done),
                *([planned(plan)] if plan else []),
                *(notify("item/started", turnId=turn, item=item) for item in live),
                *held,
                *(notify("item/completed", turnId=turn, item=item) for item in settled),
                *([planned([{**step, "status": "completed"} for step in plan])] if plan else []),
                notify("item/completed", turnId=turn, item=answer),
                notify("turn/completed", turn={"id": turn, "status": "completed",
                                               "items": [*done, *settled, *thought, answer]})]

    def v2_notifications(self, turn, *, pause=PAUSE, user=None):
        """A turn of the second multi-agent version, in the order Codex 0.172
        sent fixtures/codex/multi-agent-v2-live.jsonl: each subagent's start
        is only a subAgentActivity item, then its own turn, a wait, an
        activity item for each completion and the answer. Codex completes the
        parent's turn with a summary; this one carries the turn's full record,
        which is what the fixture's history serves."""
        def notify(method, thread=None, **params):
            return {"method": method, "params": {"threadId": thread or self.thread, **params}}
        now = int(time.time() * 1000)

        def started(id):
            return {"id": id, "rootTurnId": turn, "items": [], "itemsView": "notLoaded",
                    "status": "inProgress", "error": None, "startedAt": now // 1000,
                    "completedAt": None, "durationMs": None}

        def completed(id, items):
            return {**started(id), "items": items, "itemsView": "full", "status": "completed",
                    "completedAt": now // 1000, "durationMs": 0}
        echoed = [] if user is None else [{"id": f"{turn}-user", **user}]
        frames = [notify("turn/started", turn=started(turn)),
                  *(notify("item/completed", turnId=turn, item=item) for item in echoed)]
        spawns, reports, completions = [], [], []
        for index, child in enumerate((self.child, self.second)):
            _, path, report = V2_CHILDREN[index]
            child_turn = f"{turn}-child-{index}"
            spawn = {"id": f"{turn}-spawn-{index}", "type": "subAgentActivity", "kind": "started",
                     "agentThreadId": child, "agentPath": path, "model": self.model,
                     "reasoningEffort": self.reasoning or "low", "startedAtMs": now, "completedAtMs": None}
            spawned = {**spawn, "completedAtMs": now}
            spawns.append(spawned)
            frames += [notify("item/started", turnId=turn, item=spawn),
                       notify("thread/status/changed", child, status={"type": "idle"}),
                       notify("item/completed", turnId=turn, item=spawned),
                       notify("thread/status/changed", child, status={"type": "active", "activeFlags": []}),
                       notify("turn/started", child, turn=started(child_turn))]
            message = {"id": f"{child_turn}-report", "type": "agentMessage", "text": report,
                       "phase": "final_answer"}
            ending = {"id": f"subagent-completed-{child_turn}", "type": "subAgentActivity",
                      "kind": "completed", "agentThreadId": child, "agentPath": path,
                      "model": None, "reasoningEffort": None, "startedAtMs": now, "completedAtMs": None}
            ended = {**ending, "completedAtMs": now}
            completions.append(ended)
            reports += [notify("item/started", child, turnId=child_turn, item={**message, "text": ""}),
                        notify("item/completed", child, turnId=child_turn, item=message),
                        notify("item/started", turnId=turn, item=ending),
                        notify("thread/status/changed", child, status={"type": "idle"}),
                        notify("turn/completed", child, turn=completed(child_turn, [message])),
                        notify("item/completed", turnId=turn, item=ended)]
        # The conversation asks Arendt to look again; the message's text, as
        # Codex keeps it, is encrypted and absent. Arendt's second turn reports.
        _, path, _ = V2_CHILDREN[0]
        followup_turn = f"{turn}-child-0-followup"
        asked = {"id": f"{turn}-followup", "type": "subAgentActivity", "kind": "interacted",
                 "agentThreadId": self.child, "agentPath": path, "model": None, "reasoningEffort": None,
                 "startedAtMs": now, "completedAtMs": now}
        followup = {"id": f"{followup_turn}-report", "type": "agentMessage", "phase": "final_answer",
                    "text": V2_FOLLOWUP_REPORT}
        answered = {"id": f"subagent-completed-{followup_turn}", "type": "subAgentActivity",
                    "kind": "completed", "agentThreadId": self.child, "agentPath": path, "model": None,
                    "reasoningEffort": None, "startedAtMs": now, "completedAtMs": now}
        completions.append(asked)
        completions.append(answered)
        reports += [notify("item/completed", turnId=turn, item=asked),
                    {"_begin": self.child, "turn": followup_turn},
                    notify("thread/status/changed", self.child, status={"type": "active", "activeFlags": []}),
                    notify("turn/started", self.child, turn=started(followup_turn)),
                    notify("item/completed", self.child, turnId=followup_turn, item=followup),
                    notify("thread/status/changed", self.child, status={"type": "idle"}),
                    notify("turn/completed", self.child, turn=completed(followup_turn, [followup])),
                    notify("item/completed", turnId=turn, item=answered)]
        wait = {"id": f"{turn}-wait", "type": "collabAgentToolCall", "tool": "wait", "status": "inProgress",
                "senderThreadId": self.thread, "receiverThreadIds": [], "prompt": None, "model": None,
                "reasoningEffort": None, "agentsStates": {}}
        waited = {**wait, "status": "completed"}
        answer = {"id": f"{turn}-answer", "type": "agentMessage", "phase": "final_answer",
                  "text": "Both reviews are back: the tool rows and the docs links check out, "
                          "and the interrupt row now reads as stopped."}
        return [*frames, notify("item/started", turnId=turn, item=wait), {"_sleep": pause}, *reports,
                notify("item/completed", turnId=turn, item=waited),
                notify("item/completed", turnId=turn, item=answer),
                notify("thread/status/changed", status={"type": "idle"}),
                notify("turn/completed", turn=completed(
                    turn, [*echoed, *spawns, waited, *completions, answer]))]

    def _large_child_listing(self, params):
        """List 33 active children in two pages, as a saturated connection sees them."""
        return {
            "data": [self.large_children[-1]] if params.get("cursor") == "older"
                    else self.large_children[:-1],
            "nextCursor": None if params.get("cursor") == "older" else "older",
        }

    def _settled_children(self):
        """100 children whose server is gone, oldest first."""
        return [{"id": f"00000000-0000-4000-8000-{index:012d}", "parentThreadId": self.thread,
                 "agentNickname": f"Reviewer {index}", "agentPath": f"/root/task_{index}",
                 "status": {"type": "notLoaded"}} for index in range(1, 101)]

    def _many_settled(self, method, params):
        """The reply of a conversation with many settled children, where it differs."""
        children = self._settled_children()
        if method == "thread/list" and params.get("ancestorThreadId"):
            start, limit = int(params.get("cursor") or 0), params.get("limit", 32)
            end = start + limit
            return {"data": children[::-1][start:end],
                    "nextCursor": str(end) if end < len(children) else None}
        child = next((child for child in children if child["id"] == params.get("threadId")), None)
        if child is None or method not in ("thread/resume", "thread/read"):
            return None
        status = "interrupted" if child["agentPath"] == "/root/task_4" else "completed"
        return {"thread": {**child, "status": {"type": "idle"}}, "model": self.model,
                "initialTurnsPage": {"data": [
                    {"id": f"{child['id']}-turn", "status": status, "itemsView": "full", "items": [
                        {"id": "answer", "type": "agentMessage", "text": "Nothing to change."}]}],
                    "nextCursor": None}}

    def _spawning_turn(self):
        """The finished turn that started the settled children."""
        return {"id": "settled-children", "status": "completed", "itemsView": "full", "items": [
            {"id": f"spawn-{child['id']}", "type": "subAgentActivity", "kind": "started",
             "agentThreadId": child["id"], "agentPath": child["agentPath"]}
            for child in self._settled_children()]}

    def request(self, frame, codex_home):
        with self._changed:
            return self._request(frame, codex_home)

    def _request(self, frame, codex_home):
        self.home = codex_home
        identifier, method = frame.get("id"), frame.get("method")
        params = frame.get("params", {})
        if identifier is None:
            return []
        if method is None:
            # The client's reply to a request of the fixture's own.
            return self._replied(identifier, frame)
        after = []
        script = scripted_turn(codex_home)
        if script:
            self.name = script["name"]
        self.v2 = (Path(codex_home) / "fixture-multi-agent-v2").is_file()
        large_listing = (Path(codex_home) / "fixture-running-child-past-window").is_file()
        if large_listing and not hasattr(self, "large_children"):
            self.large_children = [
                {"id": f"00000000-0000-4000-8000-{index:012d}",
                 "parentThreadId": self.thread,
                 "agentNickname": f"Review {index:02d}" if index < 33 else "Earlier review",
                 "status": {"type": "active", "activeFlags": []}}
                for index in range(1, 34)
            ]
        large_child = next(
            (child for child in self.large_children if child["id"] == params.get("threadId")),
            None,
        ) if large_listing else None
        settled = (Path(codex_home) / "fixture-many-settled-children").is_file()
        settled_reply = self._many_settled(method, params) if settled else None
        goal_audit = Path(codex_home) / "fixture-goal-audit"
        if method in ("thread/goal/set", "thread/resume", "thread/settings/update") and goal_audit.is_file():
            asked = params.get("status") or params.get("permissions") \
                or params.get("sandboxPolicy", {}).get("type", "")
            with open_fixture_write("CODEX_HOME", goal_audit, "a") as audit:
                audit.write(f"{method} {asked}".strip() + "\n")
        idle_goal = Path(codex_home) / "fixture-idle-goal.json"
        queue = Path(codex_home) / "fixture-queue.json"
        if method == "initialize":
            user_agent = "cagents-offline-tool-rows"
            if (Path(codex_home) / "fixture-command-pid").is_file():
                user_agent = "cagents/0.162.0 offline memory-stop fixture"
            if idle_goal.is_file():
                user_agent = "cagents/0.172.0 offline idle-provider fixture"
            result = {"userAgent": user_agent, "codexHome": codex_home}
        elif settled_reply is not None:
            result = settled_reply
        elif large_child is not None and method in ("thread/resume", "thread/read"):
            result = {
                "thread": large_child,
                "initialTurnsPage": {"data": [], "nextCursor": None},
                "model": self.model,
            }
        elif method == "thread/list" and large_listing and params.get("ancestorThreadId"):
            result = self._large_child_listing(params)
        elif method in ("thread/start", "thread/resume"):
            if method == "thread/start" and script and "threadId" in script and not self.loaded:
                self.thread = str(uuid.UUID(script["threadId"]))
            thread = params.get("threadId", self.thread)
            refused_resume = Path(codex_home) / "fixture-refuse-thread-resume"
            if method == "thread/resume" and refused_resume.is_file():
                with open_fixture_write("CODEX_HOME", refused_resume, "a") as receipt:
                    receipt.write(thread + "\n")
                return [{"id": identifier, "error": {"code": -32602, "message": "Fixture refused resume"}}]
            if method == "thread/resume" and thread not in self._threads() \
                    and rollout(codex_home, thread) is not None:
                # An account switch copied this thread's rollout into this
                # account's home before resuming it here, or the server that
                # played it here is gone and left its last finished turn.
                saved = saved_state(codex_home, thread)
                if saved:
                    self._restore(saved)
                else:
                    *self.earlier, self.latest = recorded_turns(codex_home, thread) or [None]
                    self.thread = thread
            nested = thread == self.grandchild and (Path(codex_home) / "fixture-nested-child").is_file()
            if thread not in self._threads() and not nested:
                # As Codex answers for a thread that never got a message.
                return [{"id": identifier, "error": {"code": -32600, "message":
                         f"no rollout found for thread id {thread}"}}]
            parent = self._metadata(thread)["parentThreadId"]
            if parent == self.child and parent not in self.loaded:
                return [{"id": identifier, "error": {"code": -32600, "message":
                         f"cannot resume multi-agent v2 child {thread}: parent {parent} "
                         "is not loaded; resume the parent first"}}]
            self.loaded.add(thread)
            latest = self._latest(thread)
            adopted_idle = thread == self.thread and latest is None and (
                Path(codex_home) / "fixture-adopted-idle").is_file()
            if adopted_idle:
                latest = {"id": "adopted-turn", "status": "inProgress", "items": [
                    {"id": "review-notes", "type": "agentMessage",
                     "text": "Here are the notes from the earlier review."}]}
                self._store(thread, latest)
                self._advance(thread)
            if settled and latest is None and thread == self.thread:
                latest = self._spawning_turn()
            if method == "thread/start":
                catalog = self.models(codex_home)["data"]
                default = next((model for model in catalog if model.get("isDefault")), catalog[0])
                self.model = params.get("model") or self.config(codex_home).get("model") \
                    or default["model"]
                self.reasoning = params.get("config", {}).get("model_reasoning_effort")
                self.permissions = {}
            result = {"thread": self.metadata(thread), "model": self.model,
                      "reasoningEffort": self.reasoning,
                      "approvalPolicy": "on-request", "sandbox": {"type": "readOnly"},
                      "initialTurnsPage": self._page(
                          self._main_turns(codex_home, latest) if thread == self.thread
                          else [latest] if latest else [], params.get("initialTurnsPage") or {})}
            if adopted_idle:
                self._store(thread, {**latest, "status": "completed"})
                after = [{"method": "thread/status/changed", "params": {
                    "threadId": thread, "status": {"type": "idle"}}}]
            if (Path(codex_home) / "fixture-unconfirmed-model").is_file():
                del result["model"]
            permissions = Path(codex_home) / "fixture-permissions.json"
            if permissions.is_file():
                chosen = json.loads(permissions.read_text())
                result["approvalPolicy"] = chosen["approvalPolicy"]
                result["sandbox"] = chosen["sandbox"]
                if "activePermissionProfile" in chosen:
                    result["activePermissionProfile"] = chosen["activePermissionProfile"]
            else:
                chosen = {}
            result.update(copy.deepcopy(self.permissions))
            if method == "thread/resume" and not chosen.get("ignoresResume"):
                named = {setting: params[setting] for setting in ("approvalPolicy", "approvalsReviewer")
                         if setting in params}
                sandbox = params.get("sandbox")
                if sandbox is None and (
                        (Path(codex_home) / "fixture-forgets-sandbox").is_file()
                        or any(key.split(".")[0] == "sandbox_workspace_write"
                               for key in params.get("config") or {})):
                    sandbox = self.config(codex_home).get("sandbox_mode", "read-only")
                if sandbox is not None:
                    named["sandbox"] = resumed_sandbox({**params, "sandbox": sandbox},
                                                       chosen.get("sandbox_workspace_write", {}))
                    named["activePermissionProfile"] = None
                if "permissions" in params:
                    # A profile brings its own sandbox, here the workspace's.
                    named["activePermissionProfile"] = {"id": params["permissions"], "extends": ":workspace"}
                    named["sandbox"] = workspace_sandbox({})
                result.update(copy.deepcopy(named))
                if thread == self.thread:
                    self.permissions.update(named)
            resume_audit = Path(codex_home) / "fixture-resume-audit"
            if method == "thread/resume" and resume_audit.is_file():
                with open_fixture_write("CODEX_HOME", resume_audit, "a") as audit:
                    audit.write(thread + "\n")
            if method == "thread/resume" and queue.is_file() and json.loads(queue.read_text()):
                with atomic_fixture_write("CODEX_HOME", queue.with_name("fixture-queue-ran.json")) as output:
                    output.write(queue.read_text())
                with atomic_fixture_write("CODEX_HOME", queue) as output:
                    output.write("[]")
            if method == "thread/start" and (Path(codex_home) / "fixture-rollouts").is_file():
                write_rollout(codex_home, self.thread, params.get("cwd"))
            if (Path(codex_home) / "fixture-deprecated-settings").is_file():
                after.extend(deprecated_settings_notices(codex_home, thread))
            if method == "thread/resume" and thread == self.thread \
                    and (Path(codex_home) / "fixture-goals").is_file():
                self.unresumed = False
                after.append(self._goal_report())
        elif method in ("thread/goal/set", "thread/goal/get", "thread/goal/clear") \
                and (Path(codex_home) / "fixture-goals").is_file():
            return self._goal(identifier, method, params)
        elif method == "thread/settings/update" and params.keys() == {"threadId", "model", "effort"}:
            before = self.model, self.reasoning
            self.model = params["model"] or self.model
            self.reasoning = params["effort"] or self.reasoning
            result = {}
            if (self.model, self.reasoning) != before:
                after = [{"method": "thread/settings/updated", "params": {
                    "threadId": self.thread,
                    "threadSettings": {"model": self.model, "effort": self.reasoning}}}]
        elif method == "thread/settings/update" \
                and ({"threadId"} < params.keys() <= {"threadId", "approvalPolicy", "sandboxPolicy"}
                     or params.keys() == {"threadId", "approvalPolicy", "permissions"}):
            updates = Path(codex_home) / "fixture-mode-updates"
            fault = updates.read_text().strip() if updates.is_file() else ""
            if fault == "unanswered":
                return []
            if fault == "refused late":
                time.sleep(0.2)
            if fault in ("refused", "refused late"):
                return [{"id": identifier, "error": {
                    "code": -32600, "message": "Fixture Codex refuses this permission mode"}}]
            if fault:
                raise ValueError('fixture-mode-updates must be "unanswered", "refused" or "refused late"')
            # Either may be set alone, and the other stays.
            if "approvalPolicy" in params:
                self.permissions["approvalPolicy"] = params["approvalPolicy"]
            if "permissions" in params:
                self.permissions["sandbox"] = workspace_sandbox({})
                self.permissions["activePermissionProfile"] = {"id": params["permissions"]}
            elif "sandboxPolicy" in params:
                sandbox = params["sandboxPolicy"]
                if sandbox["type"] == "workspaceWrite":
                    sandbox = {**workspace_sandbox({}), **sandbox}
                self.permissions["sandbox"] = sandbox
                self.permissions["activePermissionProfile"] = None
            if (Path(codex_home) / "fixture-rollouts").is_file():
                save_state(codex_home, self.state())
            permissions = Path(codex_home) / "fixture-permissions.json"
            current = {"approvalPolicy": "on-request", "sandbox": {"type": "readOnly"},
                       **(json.loads(permissions.read_text()) if permissions.is_file() else {}),
                       **copy.deepcopy(self.permissions)}
            result = {}
            after = [{"method": "thread/settings/updated", "params": {
                "threadId": params["threadId"], "threadSettings": {
                    "approvalPolicy": current["approvalPolicy"], "sandboxPolicy": current["sandbox"],
                    "activePermissionProfile": current.get("activePermissionProfile"),
                    "model": self.model, "effort": self.reasoning}}}]
        elif method == "thread/goal/get" and idle_goal.is_file():
            # Codex also answers for a saved thread that it hasn't loaded.
            asked = params.get("threadId")
            if asked != self.thread and (asked is None or rollout(codex_home, asked) is None):
                return [{"id": identifier, "error": {"code": -32600, "message": f"thread not found: {asked}"}}]
            result = {"goal": json.loads(idle_goal.read_text())}
        elif method == "thread/read":
            thread = params["threadId"]
            if thread not in (*self._threads(), self.grandchild) and rollout(codex_home, thread) is None:
                return [{"id": identifier, "error": {"code": -32600, "message": f"thread not loaded: {thread}"}}]
            result = {"thread": self.metadata(thread)}
        elif method == "model/list":
            result = self.models(codex_home)
        elif method == "config/read":
            # Like Codex: the configured model and effort, which model/list's
            # isDefault ignores.
            config = self.config(codex_home)
            read = {key: config.get(key)
                    for key in ("model", "model_reasoning_effort", "default_permissions")}
            result = {"config": read}
            if params.get("includeLayers"):
                # The home's config.toml is the only layer here.
                result["layers"] = [{"config": config, "disabledReason": None}]
        elif method == "thread/list" and (Path(codex_home) / "fixture-turn-access").is_file():
            result = {"data": [self._metadata(self.child)] if self.child_latest else [], "nextCursor": None}
        elif method == "thread/list" and self.v2:
            # Newest first, each once its turn has started.
            result = {"data": [self._metadata(thread) for thread in (self.second, self.child)
                               if self._latest(thread) is not None], "nextCursor": None}
        elif method == "thread/list":
            result = {"data": [] if script or any((Path(codex_home) / marker).is_file()
                                                 for marker in ("fixture-web-rows", "fixture-row-diagnostics"))
                      else [self._metadata(self.child)], "nextCursor": None}
            if result["data"] and (Path(codex_home) / "fixture-nested-child").is_file():
                # Newest first, as Codex lists them.
                result["data"].insert(0, self._metadata(self.grandchild))
            if (Path(codex_home) / "fixture-unnamed-child").is_file():
                for thread in result["data"]:
                    thread["agentNickname"] = None
        elif method == "thread/turns/list":
            thread = params.get("threadId")
            latest = self._latest(thread)
            # Newest first, as Codex pages them; a subagent's every turn, so
            # each report its parent shows finds the answer it gave.
            turns = list(reversed(self.child_turns.get(thread, []))) or (
                self._main_turns(codex_home, latest) if thread == self.thread
                else [latest] if latest else [])
            result = self._page(turns, params)
        elif method == "thread/prediction/request":
            # Prediction is optional; a successful request can produce no next
            # prompt. Keep the response and its notification on the real wire.
            result = {}
            after = [{"method": "thread/prediction/updated", "params": {
                "threadId": params["threadId"], "sourceTurnId": params["sourceTurnId"],
                "result": {"type": "completed", "text": None}}}]
        elif method in ("thread/queue/add", "thread/queue/delete", "thread/queue/list") and queue.is_file():
            queued = json.loads(queue.read_text())
            if method == "thread/queue/list":
                result = {"data": queued, "nextCursor": None}
            else:
                if method == "thread/queue/add":
                    entry = {"id": str(uuid.uuid4()), "input": params["input"],
                             "clientUserMessageId": params.get("clientUserMessageId")}
                    result, left = {"queuedSubmission": entry}, [*queued, entry]
                else:
                    left = [entry for entry in queued if entry["id"] != params["queuedSubmissionId"]]
                    result = {"deleted": len(left) < len(queued)}
                with atomic_fixture_write("CODEX_HOME", queue) as output:
                    output.write(json.dumps(left))
        elif method in ("skills/list", "thread/queue/list"):
            result = {"data": [], "nextCursor": None}
        elif method == "account/read":
            # Keep limits available when the account lookup alone fails.
            if (Path(codex_home) / "fixture-account-read-error").is_file():
                return [{"id": identifier, "error": {"code": -32000, "message": "Fixture account lookup failed"}}]
            # CODEX_HOME/fixture-account-email gives an account home its own
            # login, so a second linked home is a different account.
            email = Path(codex_home) / "fixture-account-email"
            if signed_out(codex_home):
                return [{"id": identifier, "result": {"account": None, "requiresOpenaiAuth": True}}]
            if (Path(codex_home) / "fixture-account-key").is_file():
                return [{"id": identifier, "result": {"account": {"type": "apiKey"}, "requiresOpenaiAuth": True}}]
            result = {"account": {"type": "chatgpt", "planType": "free",
                                  "email": email.read_text().strip() if email.is_file() else "fixture@invalid"}}
        elif method == "account/rateLimits/read":
            # Optional usage: CODEX_HOME/fixture-rate-limits.json holds the
            # result, such as fixtures/accounts/codex-rate-limits-read.json's.
            if signed_out(codex_home):
                return [{"id": identifier, "error": {"code": -32603, "message": SIGNED_OUT}}]
            if (Path(codex_home) / "fixture-account-key").is_file():
                return [{"id": identifier, "error": {"code": -32600, "message": "The fixture's API key has no plan limits"}}]
            limits = Path(codex_home) / "fixture-rate-limits.json"
            if not limits.is_file():
                return [{"id": identifier, "error": {"code": -32601, "message": "The fixture reports no usage"}}]
            result = json.loads(limits.read_text())
        elif method == "turn/start":
            if params.get("threadId") != self.thread:
                return [{"id": identifier, "error": {"code": -32602, "message": "Prompt the fixture thread"}}]
            if (self.latest and self.latest["status"] == "inProgress"
                    or self.child_latest and self.child_latest["status"] == "inProgress"
                    and (self.child, self.child_latest["id"]) in self.interrupting):
                return [{"id": identifier, "error": {"code": -32602, "message": "Fixture turn is still active"}}]
            # The turn runs its thread and spawns (or continues) the child.
            self.loaded.update((self.thread, self.child))
            if self.v2:
                self.loaded.add(self.second)
            pause = PAUSE
            pause_file = Path(codex_home) / "fixture-turn-pause"
            if pause_file.is_file():
                try:
                    pause = float(pause_file.read_text())
                    if not 0 <= pause <= 300:
                        raise ValueError()
                except ValueError:
                    raise ValueError("fixture-turn-pause must hold seconds between 0 and 300") from None
            turn = str(uuid.uuid4())
            audit = Path(codex_home) / "fixture-turn-audit.json"
            if audit.is_file():
                require_fixture_home("CODEX_HOME", audit)
                with open_fixture_write("CODEX_HOME", audit.with_suffix(".lock"), "a") as lock:
                    fcntl.flock(lock, fcntl.LOCK_EX)
                    records = json.loads(require_fixture_home("CODEX_HOME", audit).read_text().strip() or "[]")
                    if not isinstance(records, list):
                        raise ValueError("fixture-turn-audit.json must hold an array")
                    records = records[-15:] + [{"turnId": turn,
                                               **{field: params[field] for field in ("model", "effort")
                                                  if field in params}}]
                    with atomic_fixture_write("CODEX_HOME", audit) as output:
                        output.write(json.dumps(records) + "\n")
            if params.get("model"):
                self.model = params["model"]
            if "effort" in params:
                self.reasoning = params["effort"]
            result = {"turn": {"id": turn, "status": "inProgress", "items": []}}
            self.prompts[turn] = "\n".join(part.get("text", "") for part in params.get("input", [])
                                            if part.get("type") == "text")
            self._set_latest(result["turn"])
            self._advance(self.thread)
            self._record_settings(codex_home, turn)
            home = Path(codex_home)
            error = None
            if signed_out(home):
                error = {"message": SIGNED_OUT, "codexErrorInfo": "unauthorized"}
            elif (home / "fixture-enforce-usage").is_file():
                limits = json.loads((home / "fixture-rate-limits.json").read_text())
                if limits.get("ordinaryUsageAllowed") is False:
                    error = {"message": "You've hit your usage limit",
                             "codexErrorInfo": "usageLimitExceeded"}
            if error:
                return [{"id": identifier, "result": result},
                        {"method": "turn/started", "params": {
                            "threadId": self.thread, "turn": result["turn"]}},
                        {"_sleep": pause},
                        {"method": "turn/completed", "params": {
                            "threadId": self.thread, "turn": {
                                "id": turn, "status": "failed", "items": [], "error": error}}},
                        {"method": "thread/status/changed", "params": {
                            "threadId": self.thread, "status": {"type": "idle"}}}]
            access = home / "fixture-turn-access"
            if access.is_file():
                return [{"id": identifier, "result": result},
                        *self._ask_for_access(access.read_text().strip(), params)]
            if self.v2:
                for index, child in enumerate((self.child, self.second)):
                    self._store(child, {"id": f"{turn}-child-{index}", "status": "inProgress", "items": []})
                    self._advance(child)
                return [{"id": identifier, "result": result},
                        *self.v2_notifications(turn, pause=pause,
                                               user=user_message(params) if echoes(codex_home) else None)]
            form = elicitation(codex_home)
            if form is not None:
                self.asking = {"id": f"{turn}-elicitation", "method": "mcpServer/elicitation/request",
                               "params": {"threadId": self.thread, "turnId": turn, "serverName": "fixture",
                                          "mode": "form", **form}}
                return [{"id": identifier, "result": result},
                        {"method": "turn/started", "params": {"threadId": self.thread, "turn": result["turn"]}},
                        self.asking]
            web_rows = (Path(codex_home) / "fixture-web-rows").is_file()
            diagnostics = (Path(codex_home) / "fixture-row-diagnostics").is_file()
            starts_child = not (web_rows or diagnostics or script) and (not self.child_latest or self.child_latest["status"] != "inProgress")
            if starts_child:
                self.child_latest = {"id": f"{turn}-child", "status": "inProgress", "items": []}
                self._advance(self.child)
            plan = None
            marker = Path(codex_home) / "fixture-plan"
            if not (web_rows or diagnostics) and marker.is_file():
                held = marker.read_text().strip()
                plan = float(held) if held.isdigit() else PAUSE
            after = self.notifications(turn, starts_child, pause=pause, web_rows=web_rows,
                                       diagnostics=diagnostics, plan=plan,
                                       unnamed_child=(Path(codex_home) / "fixture-unnamed-child").is_file(),
                                       user=user_message(params) if echoes(codex_home) else None,
                                       script=script)
            if script and "tokenUsage" in script:
                after.insert(1, {"method": "thread/tokenUsage/updated", "params": {
                    "threadId": self.thread, "turnId": turn, "tokenUsage": script["tokenUsage"]}})
            update = Path(codex_home) / "fixture-rate-limits-update.json"
            if update.is_file():
                after.insert(1, {"method": "account/rateLimits/updated",
                                 "params": json.loads(update.read_text())})
            if (Path(codex_home) / "fixture-stale-idle").is_file():
                pause_index = next(index for index, frame in enumerate(after) if "_sleep" in frame)
                after.insert(pause_index, {"_stale_status": True, "method": "thread/status/changed",
                                           "params": {"threadId": self.thread, "status": {"type": "idle"}}})
            held = Path(codex_home) / "fixture-turn-start-delay"
            if held.is_file():
                # Codex learns a turn's id only from this response or its
                # turn/started notification; holding both shows the moment
                # between a prompt's acceptance and its turn.
                try:
                    delay = float(held.read_text())
                    if not 0 <= delay <= 30:
                        raise ValueError()
                except ValueError:
                    raise ValueError("fixture-turn-start-delay must hold seconds between 0 and 30") from None
                return [{"_sleep": delay}, {"id": identifier, "result": result}, *after]
        elif method == "turn/steer":
            latest = self.latest if params.get("threadId") == self.thread else None
            if (latest is None or latest["status"] != "inProgress"
                    or params.get("expectedTurnId") != latest["id"]):
                return [{"id": identifier, "error": {"code": -32602, "message": "No matching active fixture turn"}}]
            result = {"turnId": latest["id"]}
            if echoes(codex_home) and not (Path(codex_home) / "fixture-unread-steers").is_file():
                after = [{"method": "item/completed", "params": {
                    "threadId": self.thread, "turnId": latest["id"],
                    "item": {"id": f"{latest['id']}-steer-{uuid.uuid4()}", **user_message(params)}}}]
        elif method == "turn/interrupt":
            thread = params.get("threadId")
            if thread not in self._threads():
                return [{"id": identifier, "error": {"code": -32602, "message": "Unknown fixture thread"}}]
            latest = self._latest(thread)
            if (latest is None or params.get("turnId") != latest["id"]
                    or latest["status"] != "inProgress"):
                return [{"id": identifier, "error": {"code": -32602, "message": "No matching active fixture turn"}}]
            self.interrupting.add((thread, latest["id"]))
            self._advance(thread)
            if not self.never_confirm_interrupt:
                interrupted = copy.deepcopy(latest)
                interrupted["status"] = "interrupted"
                for item in interrupted["items"]:
                    if item.get("status") == "inProgress":
                        item["status"] = "interrupted"
                after = [{"method": "turn/completed", "params": {"threadId": thread, "turn": interrupted}},
                         {"method": "thread/status/changed", "params": {"threadId": thread, "status": {"type": "idle"}}}]
            if self.asking is not None and self.asking["params"]["turnId"] == latest["id"]:
                # Codex withdraws the request a stopped turn was waiting on.
                after.insert(0, {"method": "serverRequest/resolved",
                                 "params": {"threadId": thread, "requestId": self.asking["id"]}})
                self.asking = None
            result = {}
        elif method in ("thread/unsubscribe", "thread/archive", "thread/unarchive"):
            result = {}
        else:
            return [{"id": identifier, "error": {"code": -32600, "message": (
                f"Invalid request: unknown variant `{method}`, expected one of {KNOWN_METHODS}")}}]
        return [{"id": identifier, "result": result}, *after]

    def _goal_report(self):
        """The main thread's goal as a notification tells it."""
        params = {"threadId": self.thread}
        if self.goal is None:
            return {"method": "thread/goal/cleared", "params": params}
        return {"method": "thread/goal/updated",
                "params": {**params, "turnId": None, "goal": copy.deepcopy(self.goal)}}

    def _goal(self, identifier, method, params):
        """A goal call, answered before the notifications of what it changed."""
        def refused(message):
            return [{"id": identifier, "error": {"code": -32600, "message": message}}]
        if params.get("threadId") != self.thread:
            saved = saved_state(self.home, params.get("threadId"))
            if saved is None:
                return refused("Unknown fixture thread")
            self._restore(saved)
            self.unresumed = True
        before = self.goal
        if method == "thread/goal/get":
            return [{"id": identifier, "result": {"goal": copy.deepcopy(before)}}]
        if method == "thread/goal/clear":
            self.goal = None
            return [{"id": identifier, "result": {"cleared": before is not None}},
                    *([self._goal_report()] if before else [])]
        objective, status = params.get("objective"), params.get("status")
        if objective is not None and not 1 <= len(objective.strip()) <= 4000:
            return refused("goal objective must be 1 to 4000 characters")
        if objective is None and before is None:
            return refused(f"cannot update goal for thread {self.thread}: no goal exists")
        # The usage of the goal so far goes out first, its status still the old one.
        usage = [self._goal_report()] if before else []
        now = int(time.time())
        self.goal = {
            **(before or {"threadId": self.thread, "tokenBudget": None, "tokensUsed": 0,
                          "timeUsedSeconds": 0, "createdAt": now}),
            "updatedAt": now, "status": status or (before or {}).get("status", "active"),
        }
        if objective is not None:
            self.goal["objective"] = objective.strip()
            self.goal_turns = 0
        if "tokenBudget" in params:
            self.goal["tokenBudget"] = params["tokenBudget"]
        return [{"id": identifier, "result": {"goal": copy.deepcopy(self.goal)}},
                *usage, self._goal_report()]

    def carry_on(self, codex_home):
        """The turn an active goal starts once its thread is idle, as Codex
        starts one whatever ended the turn before it."""
        with self._changed:
            active = self.goal is not None and self.goal["status"] == "active"
            if not active or self.unresumed or self.latest and self.latest["status"] == "inProgress":
                return []
            if self.goal_turn is not None and self.latest["id"] == self.goal_turn:
                ended = self.latest["status"]
                self.goal_turn = None
                self.goal_turns += ended == "completed"
                if ended == "failed" or self.goal_turns >= GOAL_TURNS:
                    self.goal["status"] = "blocked" if ended == "failed" else "complete"
                    return [self._goal_report()]
            started = self._request({"id": "goal", "method": "turn/start",
                                     "params": {"threadId": self.thread}}, codex_home)
            if "error" in started[0]:
                return []
            self.goal_turn = self.latest["id"]
            return [frame for frame in started if frame.get("id") != "goal"]

    def _ask_for_access(self, target, params):
        """Ask from the original read-only turn, or from its subagent."""
        if target not in ("turn", "child"):
            raise ValueError('fixture-turn-access must name "turn" or "child"')
        parent = self.latest["id"]
        frames = [{"method": "turn/started", "params": {"threadId": self.thread, "turn": self.latest}}]
        if echoes(self.home):
            frames.append({"method": "item/completed", "params": {
                "threadId": self.thread, "turnId": parent, "item": {"id": f"{parent}-user", **user_message(params)}}})
        thread, turn = self.thread, parent
        if target == "child":
            if self.child_latest and self.child_latest["status"] == "inProgress":
                # A subsequent parent turn can run while Quinn keeps working.
                return frames
            thread, turn = self.child, f"{parent}-child"
            self._advance(thread)
            self._store(thread, {"id": turn, "rootTurnId": parent, "status": "inProgress", "items": []})
            frames += [
                {"method": "item/completed", "params": {"threadId": self.thread, "turnId": parent,
                    "item": {"id": f"{parent}-spawn", "type": "subAgentActivity", "kind": "started",
                             "agentThreadId": thread, "agentNickname": "Quinn", "agentPath": "/root/review",
                             "model": self.model}}},
                {"method": "thread/settings/updated", "params": {"threadId": thread, "threadSettings": {
                    "approvalPolicy": "on-request", "sandboxPolicy": {"type": "readOnly"},
                    "activePermissionProfile": None}}},
                {"method": "turn/started", "params": {"threadId": thread, "turn": self.child_latest}},
            ]
        self.asking = {"id": f"{turn}-access", "method": "item/permissions/requestApproval", "params": {
            "threadId": thread, "turnId": turn, "itemId": f"{turn}-check",
            "reason": "Check the upstream release notes for breaking API changes.",
            "permissions": {"network": {"enabled": True}}}}
        return [*frames, self.asking]

    def _access_answered(self, asked, result):
        """Leave only the turn that received access open until interrupted."""
        frames = []

        def say(thread, text, *, finish):
            active = self._latest(thread)
            item = {"id": f"{active['id']}-answer", "type": "agentMessage", "text": text,
                    "phase": "final_answer" if finish else "commentary"}
            frames.append({"method": "item/completed", "params": {
                "threadId": thread, "turnId": active["id"], "item": item}})
            if finish:
                frames.append({"method": "turn/completed", "params": {"threadId": thread, "turn": {
                    **active, "status": "completed", "items": [*active["items"], item]}}})

        scope = result.get("scope") if result.get("permissions") == asked["permissions"] else None
        if scope == "turn":
            report, summary = "I’m checking the upstream release notes.", "Quinn is checking the release notes."
        elif scope == "session":
            # A broader grant must not pass for the turn-only scene.
            report = summary = "Network access was allowed for the whole chat."
        else:
            report, summary = "I skipped the network check.", "Quinn skipped the network check."
        say(asked["threadId"], report, finish=scope != "turn")
        if (asked["threadId"] == self.child and self.latest["id"] == self.child_latest["rootTurnId"]
                and self.latest["status"] == "inProgress"):
            say(self.thread, summary, finish=True)
        return frames

    def _replied(self, identifier, frame):
        """Continue the turn that asked once the client answers that request."""
        if self.asking is None or identifier != self.asking["id"]:
            return []
        asked, self.asking = self.asking, None
        if asked["method"] == "item/permissions/requestApproval":
            return self._access_answered(asked["params"], frame.get("result") or {})
        turn = asked["params"]["turnId"]
        reply = frame.get("result", frame.get("error"))
        answer = {"id": "answer", "type": "agentMessage", "phase": None,
                  "text": f"The form came back with {json.dumps(reply, sort_keys=True)}."}
        return [{"method": "item/completed", "params": {"threadId": self.thread, "turnId": turn, "item": answer}},
                {"method": "turn/completed", "params": {"threadId": self.thread, "turn": {
                    "id": turn, "status": "completed", "items": [answer]}}}]

    def config(self, codex_home):
        """The home's config.toml, as Codex reads it."""
        config = Path(codex_home) / "config.toml"
        if not config.is_file():
            return {}
        import tomllib

        return tomllib.loads(config.read_text())

    def models(self, codex_home):
        """Optional recorded model/list result, private to this fixture's home."""
        models = Path(codex_home) / "fixture-models.json"
        if models.is_file():
            catalog = json.loads(models.read_text())
            if not isinstance(catalog.get("data"), list) or not catalog["data"]:
                raise ValueError("fixture-models.json must hold a nonempty model/list result")
            if any(not isinstance(model.get("model"), str) or not model["model"]
                   for model in catalog["data"]):
                raise ValueError("every fixture-models.json model must have a nonempty model ID")
            return catalog
        return {"data": [{"id": "fixture-mini", "model": "fixture-mini",
                          "displayName": "Fixture Codex"}], "nextCursor": None}


def crash(ending):
    """Ends this server the way a crash does: its last words, then its status."""
    sys.stderr.write(ending["stderr"])
    sys.stderr.flush()
    os._exit(ending["status"])


def hold_resume(request, codex_home):
    """Leave a thread/resume unanswered while its home holds them."""
    held = Path(codex_home) / "fixture-hold-thread-resume"
    if request.get("method") != "thread/resume" or not held.is_file():
        return
    with open_fixture_write("CODEX_HOME", held, "a") as receipt:
        receipt.write(request["params"]["threadId"] + "\n")
    deadline = time.monotonic() + 30
    while held.is_file() and time.monotonic() < deadline:
        time.sleep(0.01)


def serve(connection, codex_home, scenario, request_lock, notifications=None):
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
    send = threading.Lock()
    def send_response(response, opcode=1):
        with send:
            connection.sendall(transport.frame(response, opcode=opcode))

    try:
        while True:
            try:
                request = transport.receive(connection, lambda payload: send_response(payload, opcode=10))
            except EOFError:
                fail_handoff_on_close(codex_home, scenario.thread)
                if scenario.never_confirm_close:
                    # A Close frame leaves the transport connected. Withhold its
                    # handshake until the peer disconnects; EOF returns immediately.
                    while connection.recv(65536):
                        pass
                raise
            if notifications is not None and request.get("method") == "initialized":
                notifications.subscribe(send_response)
            hold_resume(request, codex_home)
            with request_lock:
                responses = scenario.request(request, codex_home)
                generations = scenario.playback(responses)
            ending = Path(codex_home) / "fixture-exit.json"
            if request.get("method") == "turn/start" and ending.is_file():
                begun = next((index for index, frame in enumerate(responses) if "_sleep" in frame), len(responses))
                scenario.play(responses[:begun], send_response, request_lock, generations)
                crash(json.loads(ending.read_text()))
            def play(responses, generations):
                def publish(response):
                    if notifications is not None and "method" in response and "id" not in response:
                        notifications.publish(response)
                    else:
                        try:
                            send_response(response)
                        except OSError:
                            if notifications is None:
                                raise
                            notifications.unsubscribe(send_response)
                try:
                    scenario.play(responses, publish, request_lock, generations)
                except (EOFError, ConnectionError):
                    return
                with request_lock:
                    responses = scenario.carry_on(codex_home)
                    generations = scenario.playback(responses)
                if responses:
                    start(responses, generations)

            # A turn's later frames follow its pause on their own thread, so the
            # client's requests in the meantime are still answered.
            def start(responses, generations):
                if any("_sleep" in response for response in responses):
                    threading.Thread(target=play, args=(responses, generations), daemon=True).start()
                else:
                    play(responses, generations)
            start(responses, generations)
    finally:
        if notifications is not None:
            notifications.unsubscribe(send_response)


def main():
    home = require_fixture_home("CODEX_HOME")
    if "--version" in sys.argv:
        print("codex-cli 0.162.0 (offline tool-rows fixture)")
        return
    root = Path(os.environ["CAGENTS_TOOL_ROWS_FIXTURE_ROOT"]).resolve(strict=True)
    home = home.resolve(strict=True)
    runtime = Path(os.environ["XDG_RUNTIME_DIR"]).resolve(strict=True)
    for private in (root, runtime):
        if private.stat().st_uid != os.getuid() or private.stat().st_mode & 0o077:
            raise SystemExit("fixture requires private owned root/runtime directories")
    if not home.is_relative_to(root):
        raise SystemExit("fixture CODEX_HOME must be beneath its private root")
    args = sys.argv[1:]
    if args[:1] == ["logout"]:
        with open_fixture_write("CODEX_HOME", home / "fixture-signed-out", "w"):
            return
    address = next((arg.split("=", 1)[1] for arg in args if arg.startswith("--listen=")), None)
    if "--listen" in args:
        address = args[args.index("--listen") + 1]
    if not address and "app-server" in args:
        # The app's account check: one request per line on stdio, answered
        # in turn, until the check closes its end.
        scenario = Scenario()
        for line in sys.stdin:
            request = json.loads(line)
            if request.get("method") == "account/rateLimits/read":
                audit = home / "fixture-rate-limits-audit"
                if audit.is_file():
                    with open_fixture_write("CODEX_HOME", audit, "a") as record:
                        record.write("account/rateLimits/read\n")
                delay_file = home / "fixture-rate-limits-delay"
                if delay_file.is_file():
                    delay = float(delay_file.read_text())
                    if not 0 <= delay <= 30:
                        raise ValueError("fixture-rate-limits-delay must hold seconds between 0 and 30")
                    time.sleep(delay)
            for response in scenario.request(request, str(home)):
                if "_sleep" not in response:
                    print(json.dumps(response), flush=True)
        return
    if not address or not address.startswith("unix://"):
        raise SystemExit("fixture requires --listen unix://PATH or stdio app-server")
    path = Path(address[len("unix://"):])
    if not transport.private_listener(path.parent, runtime) or path.exists() or path.is_symlink():
        raise SystemExit("fixture requires a fresh socket beneath its private runtime")
    listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    listener.bind(str(path))
    listener.listen()
    if (home / "fixture-idle-goal.json").is_file():
        with atomic_fixture_write("CODEX_HOME", home / "fixture-idle-server-pid") as output:
            output.write(f"{os.getpid()}\n")
    command_pid = home / "fixture-command-pid"
    if command_pid.is_file():
        with atomic_fixture_write("CODEX_HOME", command_pid) as output:
            command = subprocess.Popen(["/bin/sleep", "300"])
            output.write(f"{command.pid}\n")
    scenario, request_lock = Scenario(), threading.Lock()
    while True:
        connection, _ = listener.accept()
        def worker(connection=connection):
            try:
                serve(connection, str(home), scenario, request_lock)
            except (EOFError, ConnectionError):
                pass
            finally:
                connection.close()
        threading.Thread(target=worker, daemon=True).start()


if __name__ == "__main__":
    main()
