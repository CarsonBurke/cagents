#!/bin/bash
# A chat whose agent is gone, and what sending in it does.
#
# Run it in a native-evidence session's steps, from a checkout on the build
# host, as reboot-scene.sh is (see docs/fixtures.md). It starts one
# offline agent in a channel of the fixture project, ends it, kills every
# process of the fixture's daemon, opens the window again and shows the chat;
# then it sends a message there. The agent is ended once more, and its next
# start fails. Shots:
#
#   ended          the chat, its agent gone, with nothing pressed
#   ended-sent     right after a message is sent there
#   ended-replied  once that had time to be answered
#   ended-failed   after a message whose start failed
#   ended-retried  after pressing Retry, where that is offered
#
# With `forgotten` the daemon also loses its record of the agent's process, and
# the scene stops at `ended-replied`: nothing of the agent runs, so the message
# starts it again. With `forgotten running` another process still has the
# conversation open. With `unmatched` the last process left no record of
# its end and the launch on record doesn't match, so the daemon needs a
# new boot to rule it out. Both show the refusal in `ended-replied` and
# take four more shots:
#
#   ended-narrow   the refusal in a narrow pane
#   ended-details  the refusal with its Details open
#   ended-empty    the refusal without a message in the box
#   ended-fresh    after pressing Start a new chat
#
# With `forgotten paired` the saved chat had a terminal, so the same refusal
# comes as soon as the window reopens. It shows that pane in `ended-paired`,
# its Details in `ended-paired-details` and a fresh chat in `ended-paired-fresh`.
#
# With `forgotten ends` that process ends instead, and `ended-again` shows what
# sending the refused message once more does.
#
# With `abort` only the daemon goes, by the signal its stall watchdog ends it
# with, while one chat is idle and another works, and is back three seconds
# later. The window stays open throughout. The agents' helper processes live on,
# unless `abort helpers` has them go the same way. Shots:
#
#   abort-idle, abort-working    each chat 15 seconds after that
#   abort-idle-replied, abort-working-replied    after a message sent there
#
# With `end` it stops at the first, for a phone paired with the fixture
# (scripts/mobile-pair-fixture) to go on from. With `end-again` it only ends
# the agents that run now, their daemon staying.
#
# With `paused` it reads a long chat after the service stopped its idle agent,
# which takes six minutes: start the session with --limit 1300. Shots:
#
#   paused          far back, where the reader was as the agent was stopped
#   paused-on       after scrolling further back
#   paused-start    after pressing Home
#   paused-found    after opening the first message Find has for "Step 300:"
#   paused-later    a little after the start, where Find was left
#   paused-resumed  the same, after a message from elsewhere started the agent
#   paused-end      another chat, stopped at its end: its last message is only
#                   in what the agent said, and not in the provider's file
#   paused-end-up   after scrolling back in it
#   paused-end-down after scrolling down to its end again
#
# With `antigravity` a long Antigravity chat is ended the first way, in a
# session started with --acp, and nothing is sent. Each window is opened as an
# update opens it, which takes up the agents that run and starts none. Shots:
#
#   agy          the chat, its agent gone, with nothing pressed
#   agy-back     after scrolling back
#   agy-start    after pressing Home
#   agy-unread   opened again while its saved conversation can't be opened
#   agy-retried  after pressing Retry once it can
#   agy-gone     opened again with the saved conversation deleted
#
# With `settings`, in a session started with --codex tool-rows, it compares what
# the box says of the model and the permissions of two such chats, one of them
# Codex's. The Claude one was begun in other permissions than it has now. Shots:
#
#   settings-begun   the first, in those, with its agent there
#   settings-claude  the same opened again, as after an update
#   settings-codex   the second, opened that way too
#   settings-menu    its permissions open
#   settings-chosen  after choosing Workspace write there
#   settings-sent    after a message sent in it
#
# What the window showed goes to logs/ended-SIDE.txt in the task.
set -euo pipefail
trap 'echo "ended-chat-scene: line $LINENO failed" >&2' ERR
here=$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")
. "$here/lib/fixture-home.sh"
export CAGENTS_EVIDENCE_TOOL=${CAGENTS_EVIDENCE_TOOL:-$here/../../scripts/native-evidence}
evidence() { "$CAGENTS_EVIDENCE_TOOL" --task "$CAGENTS_EVIDENCE_TASK" "$@"; }
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
fx=$CAGENTS_EVIDENCE_TASK/fixture
require_fixture_home CLAUDE_CONFIG_DIR "$fx/home/.claude"
frames=$fx/home/.claude/fixture-frames.jsonl
project=$fx/home/project
history=$fx/home/.claude/fixture-long-history
said=$CAGENTS_EVIDENCE_TASK/logs/ended-${SIDE:-side}.txt
: >"$said"

shot() {
    evidence drive hover 1,1 >/dev/null
    sleep 1
    printf '== %s\n' "$1" >>"$said"
    evidence drive --observer a11y observe >>"$said" 2>/dev/null || :
    evidence shot "$1"
}

# press PATTERN: presses the last control whose accessible name matches, which
# is in the rightmost pane. Fails where there is none.
press() {
    local at
    at=$(evidence drive --observer a11y observe 2>/dev/null | python3 -I -c 'import re,sys
at = ""
for line in sys.stdin:
    m = re.search(r"\[a\d+\]\s+(\d+),\s+(\d+)\s+(\d+)x(\d+)\s+(.*)$", line)
    if m and re.match(sys.argv[1], m[5]):
        x, y, w, h = map(int, m.groups()[:4])
        at = f"{x + w // 2},{y + h // 2}"
print(at)' "$1")
    [ -n "$at" ] || { printf 'nothing to press for %s\n' "$1" >>"$said"; return 1; }
    evidence drive click "$at" --settle 2 >/dev/null
}

# send TEXT [SHOT]: sends it, and shows the chat as it is at once as SHOT.
send() {
    press Message
    evidence drive type "$1" >/dev/null
    sleep 1
    evidence drive key Return >/dev/null
    [ -z "${2:-}" ] || evidence shot "$2"
    sleep 8
}

# reply TEXT: what the agent says to every message from here on.
reply() {
    jq -cn --arg said "$1" '{type:"assistant",uuid:"ended-say-@TURN@",message:{id:"ended-say-@TURN@",role:"assistant",content:[{type:"text",text:$said}]}},
        {type:"result",uuid:"ended-end-@TURN@",subtype:"success",is_error:false},{_end:true}' >"$frames"
}

# end_agent WHICH: kills the fixture's processes that descend from its daemon
# for `agents`, the daemon and all of them for `all`, and aborts the daemon
# alone for `daemon`, or with its agents' helpers for `helpers`.
end_agent() {
    local pids
    read -ra pids <<<"$(python3 -I - "$CAGENTS_EVIDENCE_TASK/rt" "$1" <<'PY'
import os, sys
runtime = f"XDG_RUNTIME_DIR={sys.argv[1]}".encode()
parents, daemons = {}, set()
for pid in filter(str.isdigit, os.listdir("/proc")):
    try:
        stat = open(f"/proc/{pid}/stat").read()
        environ = open(f"/proc/{pid}/environ", "rb").read().split(b"\0")
        exe = os.path.basename(os.readlink(f"/proc/{pid}/exe"))
    except OSError:
        continue
    parents[int(pid)] = int(stat.rpartition(")")[2].split()[1])
    if exe == "cagentsd" and runtime in environ:
        daemons.add(int(pid))
found = set(daemons)
while more := {pid for pid, parent in parents.items() if parent in found} - found:
    found |= more
alone = {pid for pid in daemons if parents[pid] not in daemons}
print(*sorted({"all": found, "agents": found - daemons, "daemon": alone, "helpers": daemons}[sys.argv[2]]))
PY
)"
    [ "${#pids[@]}" -gt 0 ] || { echo 'nothing to end in this session' >&2; exit 1; }
    case $1 in
    daemon | helpers)
        # A core takes longer to write than the daemon is to be away: the
        # kernel leaves out one limited to a byte.
        for pid in "${pids[@]}"; do prlimit --pid "$pid" --core=1; done
        kill -ABRT "${pids[@]}"
        ;;
    *) kill -KILL "${pids[@]}" ;;
    esac
}

if [ "${1:-}" = end-again ]; then
    end_agent agents
    exit
fi

# agent_runs: whether a provider of the fixture runs.
agent_runs() {
    python3 -I - "$fx/home" <<'PY'
import os, sys
home = f"HOME={sys.argv[1]}".encode()
for pid in filter(str.isdigit, os.listdir("/proc")):
    try:
        environ = open(f"/proc/{pid}/environ", "rb").read().split(b"\0")
        command = open(f"/proc/{pid}/cmdline", "rb").read().split(b"\0")
    except OSError:
        continue
    if home in environ and b"--input-format" in command:
        sys.exit(0)
sys.exit(1)
PY
}

if [ "${1:-}" = paused ]; then
    # check_steps [LIVE]: what the agent says, and what it says that its
    # provider doesn't save. A provider is stopped once what it wrote to its
    # prompt cache expired.
    check_steps() {
        jq -cn --arg live "${1:-}" '{type:"stream_event",uuid:"paused-start-@TURN@",event:{type:"message_start",message:{id:"paused-say-@TURN@",role:"assistant",usage:{input_tokens:7,cache_creation_input_tokens:4000,cache_creation:{ephemeral_5m_input_tokens:4000}}}}},
            {type:"assistant",uuid:"paused-say-@TURN@",message:{id:"paused-say-@TURN@",role:"assistant",content:[{type:"text",text:"Every step is checked."}]}},
            (if $live == "" then empty else {_live:true,type:"assistant",uuid:"paused-live-@TURN@",message:{id:"paused-live-@TURN@",role:"assistant",content:[{type:"text",text:$live}]}} end),
            {type:"result",uuid:"paused-end-@TURN@",subtype:"success",is_error:false},{_end:true}' >"$frames"
    }
    # start_steps TITLE NAME: starts an agent in a channel of its own.
    start_steps() {
        local channel
        channel=$(evidence cli --json channel spawn --repository "$project" --title "$1" |
            jq -r 'first(.. | objects | (.channel_id // .id) | strings)')
        evidence cli --json agent spawn --provider claude --model haiku --surface chat \
            --repository "$project" --channel "$channel" --name "$2" \
            --prompt 'Check every step' | jq -r 'first(.. | objects | (.session_id // .id) | strings)'
        sleep 10
    }
    echo '600 300' >"$history"
    evidence cli project open "$project" >/dev/null
    check_steps 'This last message is not in the saved file.'
    start_steps 'Repeat the steps' repeats >/dev/null
    check_steps
    agent=$(start_steps 'Check the steps' steps)
    rm -f "$history"
    press 'Open channel Check the steps'
    sleep 3
    back() { evidence drive scroll --at "${CHAT_AT:-900,450}" v --settle 3 -- "$1" >/dev/null; }
    back -120
    agent_runs || { echo 'no agent runs' >&2; exit 1; }
    until ! agent_runs; do
        [ "$SECONDS" -lt 700 ] || { echo 'the agent was not stopped' >&2; exit 1; }
        sleep 5
    done
    sleep 3
    shot paused
    for _ in 1 2 3 4; do back -60; done
    shot paused-on
    evidence drive key Home --settle 5 >/dev/null
    shot paused-start
    evidence drive key ctrl+f >/dev/null
    evidence drive type 'Step 300:' >/dev/null
    sleep 3
    evidence drive key Return --settle 3 >/dev/null
    shot paused-found
    evidence drive key Escape >/dev/null
    back 40
    shot paused-later
    ! agent_runs || { echo 'reading started the agent' >&2; exit 1; }
    evidence cli agent send "$agent" 'Check them once more' >>"$said" 2>&1
    sleep 12
    agent_runs || { echo 'the agent did not start again' >&2; exit 1; }
    shot paused-resumed
    press 'Open channel Repeat the steps'
    sleep 3
    shot paused-end
    # Far past the messages that its agent left.
    for _ in $(seq 8); do back -60; done
    shot paused-end-up
    for _ in $(seq 10); do back 60; done
    shot paused-end-down
    exit
fi

provider=(claude --model haiku) prompt='Tidy the documentation'
if [ "${1:-}" = antigravity ]; then
    provider=(agy) prompt='Take the long way round'
    echo 150 >"$fx/acp/agy/long-steps"
fi
if [ "${1:-}" = settings ]; then
    provider+=(--permission-mode plan)
    evidence env cp "$here/../../fixtures/accounts/claude-initialize-models.json" \
        "$fx/home/.claude/fixture-models.json"
    evidence env sh -c 'mkdir -p "$CODEX_HOME"; touch "$CODEX_HOME/fixture-rollouts"
        echo 1 >"$CODEX_HOME/fixture-turn-pause"; printf "%s\n" "$1" >"$CODEX_HOME/fixture-models.json"' sh \
        '{"data":[{"id":"offline-mini","model":"offline-mini","displayName":"Offline Mini","isDefault":true,"defaultReasoningEffort":"medium","supportedReasoningEfforts":[{"reasoningEffort":"low"},{"reasoningEffort":"medium"},{"reasoningEffort":"high"}]}],"nextCursor":null}'
fi
reply 'The documentation is tidy. Two pages had old links, and both are fixed.'
evidence cli project open "$project" >/dev/null
channel=$(evidence cli --json channel spawn --repository "$project" --title 'Tidy the docs' |
    jq -r 'first(.. | objects | (.channel_id // .id) | strings)')
evidence cli agent spawn --provider "${provider[@]}" --surface chat \
    --repository "$project" --channel "$channel" --name docs \
    --prompt "$prompt" >/dev/null
sleep 6
press 'Open channel Tidy the docs'

if [ "${1:-}" = abort ]; then
    jq -cn '{type:"assistant",uuid:"ended-work-@TURN@",message:{id:"ended-work-@TURN@",role:"assistant",content:[{type:"text",text:"I am reading the pages one by one."}]}},
        {_sleep:600},{type:"result",uuid:"ended-work-end-@TURN@",subtype:"success",is_error:false},{_end:true}' >"$frames"
    busy=$(evidence cli --json channel spawn --repository "$project" --title 'Check the pages' |
        jq -r 'first(.. | objects | (.channel_id // .id) | strings)')
    evidence cli agent spawn --provider claude --model haiku --surface chat \
        --repository "$project" --channel "$busy" --name pages \
        --prompt 'Check every page' >/dev/null
    sleep 6
    press 'Open channel Check the pages'
    end_agent "${2:-daemon}"
    sleep 3
    evidence cli daemon start >>"$said" 2>&1
    sleep 15
    shot abort-working
    reply 'All the pages are in order.'
    press 'Open channel Tidy the docs'
    shot abort-idle
    send 'Check the links once more'
    shot abort-idle-replied
    press 'Open channel Check the pages'
    send 'What did you find?'
    shot abort-working-replied
    exit
fi

# leave: closes the window, and ends the daemon and what it runs.
leave() {
    # The window first: native-evidence takes one that is killed for a failure.
    evidence nested niri msg action close-window >/dev/null
    # That the first window exited is still noted once another is open.
    if [ -n "${opened:-}" ]; then
        timeout 60 tail --pid="$opened" -f /dev/null
    else
        timeout 60 bash -c 'until [ -f "$1" ]; do sleep 0.2; done' - "$CAGENTS_EVIDENCE_TASK/session/app-exited"
    fi
    end_agent all
    sleep 1
}
# come_back [OPTION]: opens the window again with that option, and the chat in
# it.
come_back() {
    nohup "$CAGENTS_EVIDENCE_TOOL" --task "$CAGENTS_EVIDENCE_TASK" relaunch "$@" \
        </dev/null >"$CAGENTS_EVIDENCE_TASK/logs/ended-relaunch-${SIDE:-side}.log" 2>&1 &
    opened=$!
    evidence drive wait 'Tidy the docs' --timeout 90 >/dev/null
    sleep 8
    press 'Open channel Tidy the docs' || :
}
# read_again: as an update does, opens the window and the chat again with no
# agent to answer for what it said.
read_again() {
    evidence cli daemon start >>"$said" 2>&1
    come_back --restore-existing-only
}

if [ "${1:-}" = settings ]; then
    press 'Choose permissions, now Plan'
    press 'Auto-accept edits'
    shot settings-begun
    channel=$(evidence cli --json channel spawn --repository "$project" --title 'Check the build' |
        jq -r 'first(.. | objects | (.channel_id // .id) | strings)')
    evidence cli agent spawn --provider codex --model offline-mini --reasoning-effort high \
        --permission-mode full --surface chat --repository "$project" --channel "$channel" \
        --name build --prompt 'Check the build' >/dev/null
    sleep 12
    end_agent agents
    sleep 4
    leave
    read_again
    sleep 20
    shot settings-claude
    press 'Open channel Check the build'
    sleep 20
    shot settings-codex
    # Before, there is nothing to press.
    press 'Choose permissions' || exit 0
    evidence shot settings-menu
    press 'Workspace write'
    shot settings-chosen
    send 'And once more'
    shot settings-sent
    exit
fi
if [ "${1:-}" = antigravity ]; then
    # Its rounds take 0.15 seconds each.
    evidence drive wait 'Finished 150 rounds' --timeout 120 >/dev/null || sleep 20
fi
# An agent whose process is gone is not one the next daemon takes up.
end_agent agents
sleep 4
leave
if [ "${1:-}" = antigravity ]; then
    saved=$fx/home/.gemini/antigravity-cli/conversations
    loads() { grep -c '"method":"session/load"' "$fx/acp/agy/frames.log" || :; }
    loaded=$(loads)
    read_again
    sleep 40
    shot agy
    evidence drive scroll --at "${CHAT_AT:-900,450}" v --settle 3 -- -120 >/dev/null
    shot agy-back
    evidence drive key Home --settle 5 >/dev/null
    shot agy-start
    leave
    chmod 000 "$saved"
    read_again
    sleep 40
    shot agy-unread
    chmod 700 "$saved"
    # Before, there is nothing to press.
    press Retry || :
    sleep 3
    shot agy-retried
    leave
    mv "$saved" "$saved-deleted"
    read_again
    sleep 40
    shot agy-gone
    [ "$(loads)" = "$loaded" ] || { echo 'reading started the agent' >&2; exit 1; }
    exit
fi
if [ "${1:-}" = forgotten ] || [ "${1:-}" = unmatched ]; then
    python3 -I - "$fx/data" "$1" "${2:-}" <<'PYTHON'
import json, pathlib, sqlite3, sys
store, = pathlib.Path(sys.argv[1]).rglob("workspace-model.sqlite3")
with sqlite3.connect(store) as db:
    if sys.argv[2] == "unmatched":
        (actor, encoded), = db.execute("SELECT actor,ownership FROM native_actor_ownerships")
        ownership = json.loads(encoded)
        body = ownership.get("pending", ownership)
        body["source"]["launch"]["recipe"]["arguments"].append("--fixture-recipe-mismatch")
        db.execute("UPDATE native_actor_ownerships SET ownership=? WHERE actor=?", (json.dumps(ownership), actor))
    else:
        for table in ("native_actor_cursors", "native_actor_ownerships"):
            db.execute(f"DELETE FROM {table}")
    if sys.argv[3] == "paired":
        # As in a chat opened from the terminal, the saved card alone
        # remembers its CLI view. Nothing is launched or left running.
        (pane, encoded), = db.execute("SELECT id,descriptor FROM panes WHERE kind='chat' AND provider='Claude'")
        chat = json.loads(encoded)
        recipe = chat["launch"]["recipe"]
        chat["terminal"] = {
            "id": chat["id"], "launch": recipe, "transcript_path": None, "resume_hint": None,
            "continuity": {"relaunch_available": {"recipe": recipe, "last_exit": None}},
        }
        db.execute("UPDATE panes SET descriptor=? WHERE id=?", (json.dumps(chat), pane))
PYTHON
fi
if [ "${2:-}" = running ] || [ "${2:-}" = ends ]; then
    transcript=$(find "$fx/home/.claude/projects" -name '*.jsonl' -printf '%T@ %f\n' | sort -n | tail -1)
    conversation=${transcript##* }
    mkdir -p "$fx/still-running"
    cp /bin/sh "$fx/still-running/claude"
    # It waits for a line that never comes.
    mkfifo "$fx/still-running/wait"
    (cd "$project" && exec "$fx/still-running/claude" -c 'read -r _' claude \
        --resume "${conversation%.jsonl}" <>"$fx/still-running/wait") &
    running=$!
    trap 'kill "$running" 2>/dev/null || :' EXIT
fi
come_back
# A window says nothing of a chat it can't reach while its attempts go on.
sleep 40
if [ "${2:-}" = paired ]; then
    shot ended-paired
    press '^Details '
    shot ended-paired-details
    press 'Start a new chat'
    sleep 4
    shot ended-paired-fresh
    exit 0
fi
shot ended
[ "${1:-}" != end ] || exit 0

reply 'I checked the links again. All of them work.'
send 'Check the links once more' ended-sent
shot ended-replied
if [ "${1:-}" = forgotten ] || [ "${1:-}" = unmatched ]; then
    case ${2:-$1} in
    running | unmatched)
        # Use the session's own compositor. A neighbouring shell prompt
        # could show the build host's login name.
        evidence nested niri msg action set-column-width 900 >/dev/null
        shot ended-narrow
        evidence nested niri msg action set-column-width '100%' >/dev/null
        sleep 1
        press 'Show technical details'
        shot ended-details
        press 'Hide technical details'
        press Message
        evidence drive key ctrl+a >/dev/null
        evidence drive key ctrl+x >/dev/null
        shot ended-empty
        press Message
        evidence drive key ctrl+v >/dev/null
        sleep 1
        press 'Start a new chat'
        sleep 4
        shot ended-fresh
        ;;
    ends)
        kill "$running"
        press Message
        evidence drive key Return >/dev/null
        sleep 8
        shot ended-again
        ;;
    esac
    exit 0
fi

end_agent agents
sleep 4
touch "$fx/home/.claude/fixture-fail-resume"
send 'And the images'
shot ended-failed
press Retry || press 'Try again' || press Reconnect || :
sleep 8
shot ended-retried
