#!/bin/bash
# A Claude conversation with many background subagents and two scheduled
# runs, for native evidence of where a chat shows its helpers and what it
# will do next: the inspector's Agents and Scheduled sections, and the header
# over a subagent's transcript.
#
# Run from a checkout on the build host, with CAGENTS_EVIDENCE_TASK naming a
# scripts/native-evidence task (see "Native evidence" in docs/development.md),
# inside a ready session:
#
#   scripts/native-evidence start after --width 1200
#   tests/fixtures/inspector-activity-scene.sh
#   scripts/native-evidence stop
#
# From a cagents session, give `scripts/native-evidence --remote fw16 pair` a
# steps file that runs it as `CAGENTS_EVIDENCE_TASK=$task
# "$tool/tests/fixtures/inspector-activity-scene.sh"`.
#
# One turn replays frames written for it here, as Claude Code 2.1.325 streams
# them: a recurring CronCreate job and a ScheduleWakeup, then the background
# agents tests/fixtures/many-subagents-frames.py writes, three of which keep
# working after the turn answers, one fails and five finish. Shots:
#
#   activity-chat       the conversation with the inspector open
#   activity-subagent   a working subagent's transcript, chosen where the
#                       pane lists its subagents
#   activity-narrow     the same at a narrow column width
#   activity-scheduled  the inspector's Scheduled section, back in the
#                       conversation
#
# A state that does not appear is logged and the scene goes on, so a missing
# state is visible in the log and the shot.
set -u
. "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
require_fixture_home CLAUDE_CONFIG_DIR "$CAGENTS_EVIDENCE_TASK/fixture/home/.claude"
: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"

here=$(cd "$(dirname "$0")" && pwd)
ne=${CAGENTS_EVIDENCE_COMMAND:-$here/../../scripts/native-evidence}
fixture=$CAGENTS_EVIDENCE_TASK/fixture
config=$fixture/home/.claude
narrow_width=${CAGENTS_EVIDENCE_NARROW_WIDTH:-640}

log() { printf '== %s %s\n' "$(date +%T)" "$*"; }
# The centre of the last observed target matching the extended regular
# expression $1, as X,Y: an accessible name ([aN]) or a run of text read from
# the screen ([tN]).
locate() {
    "$ne" drive observe 2>/dev/null |
        sed -nE 's/^ *\[[at][0-9]+\] +([0-9]+), +([0-9]+) +([0-9]+)x([0-9]+) +(.*)$/\1 \2 \3 \4 \5/p' |
        grep -E -- "$1" | tail -1 |
        awk '{printf "%d,%d", $1 + $3 / 2, $2 + $4 / 2}'
}
shot() {
    "$ne" drive hover 1,1 >/dev/null 2>&1
    sleep 1
    "$ne" shot "$1" >/dev/null || { log "shot failed: $1"; return 1; }
    log "shot $1"
}
# Waits up to $2 seconds for text matching $1 to show.
wait_for() {
    for _ in $(seq "$2"); do
        "$ne" drive observe 2>/dev/null | grep -qE -- "$1" && return 0
        sleep 1
    done
    log "did not appear: $1"
    return 1
}
# Clicks the target matching $1.
press() {
    local at
    at=$(locate "$1")
    if [ -z "$at" ]; then
        log "not found: $1"
        return 1
    fi
    "$ne" drive click "$at" >/dev/null 2>&1
    sleep 2
}
ms() { echo $(($(date +%s) * 1000)); }
# The start of the next ten-minute mark, in milliseconds, with the fixed lag
# Claude Code gives a recurring job.
next_ten() { echo $(($(date +%s) / 600 * 600 * 1000 + 600000 + 16600)); }

mkdir -p "$config"
agents=$(mktemp -p "$CAGENTS_EVIDENCE_TASK" agents.XXXXXX.jsonl)
trap 'rm -f -- "$agents"' EXIT
python3 "$here/many-subagents-frames.py" "$agents" --finished 5
{
    cat <<EOF
{"type":"assistant","uuid":"activity-cron-@TURN@","message":{"id":"activity-cron-@TURN@","role":"assistant","content":[{"type":"tool_use","id":"toolu_cron_@TURN@","name":"CronCreate","input":{"cron":"*/10 * * * *","prompt":"Check the CI run for main and fix what fails.","recurring":true}}]}}
{"type":"user","uuid":"activity-cron-result-@TURN@","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_cron_@TURN@","content":"Scheduled recurring job 4cdd16d5 (Every 10 minutes). Session-only (not written to disk, dies when Claude exits). Auto-expires after 7 days."}]},"tool_use_result":{"id":"4cdd16d5","humanSchedule":"Every 10 minutes","recurring":true,"durable":false,"nextFireAt":$(next_ten)}}
{"type":"assistant","uuid":"activity-wake-@TURN@","message":{"id":"activity-wake-@TURN@","role":"assistant","content":[{"type":"tool_use","id":"toolu_wake_@TURN@","name":"ScheduleWakeup","input":{"delaySeconds":1200,"reason":"waiting for the release build","prompt":"<<autonomous-loop-dynamic>>"}}]}}
{"type":"user","uuid":"activity-wake-result-@TURN@","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_wake_@TURN@","content":"Wakeup scheduled."}]},"tool_use_result":{"scheduledFor":$(($(ms) + 1200 * 1000)),"clampedDelaySeconds":1200,"wasClamped":false}}
EOF
    cat "$agents"
} >"$config/fixture-frames.jsonl"
printf '%s\n' "Three checks are still running; the soak test failed." >"$config/fixture-reply.md"
printf '%s\n' 1 >"$config/fixture-first-turn-seconds"

"$ne" cli project open "$fixture/home/project" >/dev/null 2>&1 || log "project open failed"
sleep 2
"$ne" cli --json agent spawn --provider claude --model haiku --surface chat \
    --repository "$fixture/home/project" --prompt 'Run the release checks in the background.' \
    >/dev/null || log "spawn failed"
# The conversation opens from its channel's row in the sidebar once its turn
# has answered.
opened=
for _ in $(seq 20); do
    sleep 4
    "$ne" drive hover 1,1 >/dev/null 2>&1
    row=$(locate 'Open channel Run the release')
    [ -n "$row" ] || continue
    "$ne" drive click "$row" >/dev/null 2>&1
    sleep 3
    "$ne" drive observe 2>/dev/null | grep -qE 'still running' || continue
    opened=1
    break
done
rm -f "$config/fixture-frames.jsonl"
if [ -z "$opened" ]; then
    "$ne" shot activity-did-not-open >/dev/null 2>&1
    log "the conversation did not open"
    exit 1
fi
# Every finished agent has reported.
wait_for 'soak test' 30
sleep 2
if ! "$ne" drive observe 2>/dev/null | grep -q 'Source control'; then
    "$ne" drive key alt+i >/dev/null 2>&1
    sleep 2
fi
shot activity-chat

press 'Profile the render loop'
wait_for 'frame_times' 10
shot activity-subagent
"$ne" nested niri msg action set-column-width "$narrow_width" >/dev/null 2>&1 ||
    log "could not narrow the column"
sleep 2
shot activity-narrow
# An absolute percentage restores the full viewport deterministically.
"$ne" nested niri msg action set-column-width '100%' >/dev/null 2>&1
sleep 2

# Back in the conversation, the inspector, still open, lists what is
# scheduled. Before the inspector listed subagents, the way back was the strip's Main
# tab.
if [ "${SIDE:-}" = before ]; then
    press 'Main conversation'
else
    "$ne" drive key Escape >/dev/null 2>&1
    sleep 1
fi
if ! "$ne" drive observe 2>/dev/null | grep -q 'Source control'; then
    "$ne" drive key alt+i >/dev/null 2>&1
    sleep 2
fi
wait_for 'Stop all' 10
shot activity-scheduled
