#!/bin/bash
# A computer that lost power with work under way, and what cagents shows once
# it is back: which chats were cut off, what each lost and how to go on.
#
# Run it in a native-evidence session's steps, from a checkout on the build
# host (see "A computer that lost power" in docs/fixtures.md). In one channel
# of the fixture project it starts
#
#   parser    in the middle of a turn, a command running
#   release   in the middle of a turn, with a message queued behind it
#   suite     its turn is over, a command it left running in the background
#   docs      its turn is over, nothing left running, a draft in its composer
#   question  waiting for an answer
#
# and a terminal. Then every process of the fixture's daemon is killed at once,
# each record of this boot names an earlier one, as after a restart of the
# computer, and the window opens again. Shots: power-before, power-after and
# power-NAME for each chat. What the CLI says of them goes to
# logs/power-SIDE.txt in the task.
#
# With `crash` the boot stays the same: only the background service and what
# it ran died.
set -euo pipefail
here=$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")
. "$here/lib/fixture-home.sh"
: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"
export CAGENTS_EVIDENCE_TOOL=${CAGENTS_EVIDENCE_TOOL:-$here/../../scripts/native-evidence}
evidence() { "$CAGENTS_EVIDENCE_TOOL" --task "$CAGENTS_EVIDENCE_TASK" "$@"; }
fx=$CAGENTS_EVIDENCE_TASK/fixture
require_fixture_home HOME "$fx/home"
require_fixture_home CLAUDE_CONFIG_DIR "$fx/home/.claude"
ending=${1:-reboot}
case $ending in
    reboot | crash) ;;
    *)
        printf 'usage: reboot-scene.sh [crash]\n' >&2
        exit 2
        ;;
esac
frames=$fx/home/.claude/fixture-frames.jsonl
project=$fx/home/project
runtime=$CAGENTS_EVIDENCE_TASK/rt
said=$CAGENTS_EVIDENCE_TASK/logs/power-${SIDE:-side}.txt
: >"$said"

shot() {
    evidence drive hover 1,1 >/dev/null
    sleep 1
    evidence shot "$1"
}

say() { # what the CLI answers, in the log
    printf '$ cagents %s\n' "$*" >>"$said"
    evidence cli "$@" >>"$said" 2>&1 || printf '(exit %s)\n' "$?" >>"$said"
}

# start NAME PROMPT, with the turn's frames on standard input
start() {
    cat >"$frames"
    evidence cli agent spawn --provider claude --model haiku --surface chat \
        --repository "$project" --channel "$channel" --name "$1" --prompt "$2" >/dev/null
    # Its first turn reads the frames as it starts.
    sleep 5
}

# press PATTERN [last]: presses the first control whose accessible name matches,
# or the last.
press() {
    local at
    at=$(evidence drive --observer a11y observe 2>/dev/null | python3 -I -c 'import re,sys
for line in sys.stdin:
    m = re.search(r"\[a\d+\]\s+(\d+),\s+(\d+)\s+(\d+)x(\d+)\s+(.*)$", line)
    if m and re.match(sys.argv[1], m[5]):
        x, y, w, h = map(int, m.groups()[:4])
        print(f"{x + w // 2},{y + h // 2}")' "$1" | if [ "${2:-}" = last ]; then tail -n 1; else sed -n 1p; fi)
    [ -n "$at" ] || { printf 'nothing to press for %s\n' "$1" >>"$said"; return 0; }
    evidence drive click "$at" --settle 3 >/dev/null
}

# The processes the fixture's daemon runs, itself included. Everything of the
# session has its runtime directory, so go by what descends from a daemon.
ours() {
    python3 -I - "$runtime" <<'PY'
import os, sys
runtime = f"XDG_RUNTIME_DIR={sys.argv[1]}".encode()
parents, found = {}, set()
for pid in filter(str.isdigit, os.listdir("/proc")):
    try:
        stat = open(f"/proc/{pid}/stat").read()
        environ = open(f"/proc/{pid}/environ", "rb").read().split(b"\0")
        exe = os.path.basename(os.readlink(f"/proc/{pid}/exe"))
    except OSError:
        continue
    parents[int(pid)] = int(stat.rpartition(")")[2].split()[1])
    if exe == "cagentsd" and runtime in environ:
        found.add(int(pid))
while True:
    more = {pid for pid, parent in parents.items() if parent in found} - found
    if not more:
        break
    found |= more
print(*sorted(found))
PY
}

evidence cli project open "$project" >/dev/null
channel=$(evidence cli --json channel spawn --repository "$project" --title 'Release checks' |
    python3 -c 'import json,sys
def find(v):
    if isinstance(v, dict):
        for k in ("channel_id", "id"):
            if isinstance(v.get(k), str): return v[k]
        v = list(v.values())
    if isinstance(v, list):
        for x in v:
            r = find(x)
            if r: return r
print(find(json.load(sys.stdin)) or "")')

start parser 'Fix the parser and run its tests' <<'FRAMES'
{"type":"assistant","uuid":"power-say-@TURN@","message":{"id":"power-say-@TURN@","role":"assistant","content":[{"type":"text","text":"The parser drops the last line. I fixed that and am running its tests."}]}}
{"type":"assistant","uuid":"power-test-@TURN@","message":{"id":"power-test-@TURN@","role":"assistant","content":[{"type":"tool_use","id":"power-tool-@TURN@","name":"Bash","input":{"command":"cargo test -p parser","description":"Run the parser's tests"}}]}}
{"_sleep":3600}
FRAMES
start release 'Draft the release notes' <<'FRAMES'
{"type":"assistant","uuid":"power-say-@TURN@","message":{"id":"power-say-@TURN@","role":"assistant","content":[{"type":"text","text":"Reading the merged pull requests."}]}}
{"_sleep":3600}
FRAMES
evidence cli agent send release 'Leave out the internal changes' >/dev/null ||
    printf 'the second message was refused\n' >>"$said"
start suite 'Run the whole suite in the background' <<'FRAMES'
{"type":"assistant","uuid":"power-run-@TURN@","message":{"id":"power-run-@TURN@","role":"assistant","content":[{"type":"tool_use","id":"power-suite-@TURN@","name":"Bash","input":{"command":"scripts/run-suite --all","description":"Run the whole suite","run_in_background":true}}]}}
{"type":"system","subtype":"background_tasks_changed","uuid":"power-level-@TURN@","tasks":[{"task_id":"b-suite","task_type":"local_bash","description":"Run the whole suite"}]}
{"type":"system","subtype":"task_started","uuid":"power-started-@TURN@","task_id":"b-suite","tool_use_id":"power-suite-@TURN@","description":"Run the whole suite","is_backgrounded":true,"task_type":"local_bash"}
{"type":"user","uuid":"power-result-@TURN@","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"power-suite-@TURN@","content":"Command running in background with ID: b-suite."}]}}
{"type":"assistant","uuid":"power-wait-@TURN@","message":{"id":"power-wait-@TURN@","role":"assistant","content":[{"type":"text","text":"The suite is running. I'll report once it finishes."}]}}
{"type":"result","uuid":"power-end-@TURN@","subtype":"success","is_error":false}
{"_end":true}
FRAMES
start docs 'Tidy the documentation' <<'FRAMES'
{"type":"assistant","uuid":"power-say-@TURN@","message":{"id":"power-say-@TURN@","role":"assistant","content":[{"type":"text","text":"The documentation is tidy."}]}}
{"type":"result","uuid":"power-end-@TURN@","subtype":"success","is_error":false}
{"_end":true}
FRAMES
start question 'Look into the crash reports' <<'FRAMES'
{"type":"control_request","request_id":"power-ask-@TURN@","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","tool_use_id":"power-asked-@TURN@","input":{"questions":[{"question":"Which crash report should I start with?","header":"Report","multiSelect":false,"options":[{"label":"Newest","description":"From this morning"},{"label":"Most frequent","description":"Seen 40 times"}]}]}}}
{"_sleep":3600}
FRAMES
rm -f -- "$frames"
evidence cli terminal spawn --cwd "$project" -- bash -c 'echo "watching the logs"; exec bash' >/dev/null ||
    printf 'no terminal\n' >>"$said"

press 'Open channel Release checks'
press 'Chat pane docs'
# Panes stand side by side: the pane just opened is the rightmost shown.
press 'Message' last
evidence drive type 'Then check the links' >/dev/null || printf 'no draft\n' >>"$said"
sleep 3
shot power-before
evidence drive observe >"$said.before"
printf '== before\n' >>"$said"
say agent list

# The window first: native-evidence takes one that is killed for a failure.
evidence nested niri msg action close-window >/dev/null
sleep 2
read -ra pids <<<"$(ours)"
[ "${#pids[@]}" -gt 0 ] || { echo 'no daemon runs in this session' >&2; exit 1; }
kill -KILL "${pids[@]}"
sleep 1
if [ "$ending" = reboot ]; then
    python3 -I "$here/cleared-terminal-recovery.py" reboot "$fx" >>"$said"
fi
nohup "$CAGENTS_EVIDENCE_TOOL" --task "$CAGENTS_EVIDENCE_TASK" relaunch \
    </dev/null >"$CAGENTS_EVIDENCE_TASK/logs/power-relaunch.log" 2>&1 &
evidence drive wait 'Release checks' --timeout 90 >/dev/null
sleep 8
shot power-after
evidence drive observe >"$said.after"
printf '== after\n' >>"$said"
say agent list
say resume --list
for name in parser release suite docs question; do say agent status "$name"; done
press 'Open channel Release checks'
evidence drive observe >"$said.channel"
for name in parser release suite docs question; do
    # The first is called by its channel in its tab.
    [ "$name" = parser ] && press '(Chat|Terminal) pane (parser|Release checks)' ||
        press "(Chat|Terminal) pane $name"
    shot "power-$name"
done
