#!/bin/bash
# A Claude conversation that schedules work to run by itself, for native
# evidence of how the composer footer shows a chat on a loop.
#
# Run from a checkout on the build host, with CAGENTS_EVIDENCE_TASK naming a
# scripts/native-evidence task (see "Native evidence" in docs/development.md),
# inside a ready session:
#
#   scripts/native-evidence start after --width 1200
#   tests/fixtures/chat-loop-scene.sh
#   scripts/native-evidence stop
#
# From a cagents session, give `scripts/native-evidence --remote fw16 pair` a
# steps file that runs it as `CAGENTS_EVIDENCE_TASK=$task
# "$tool/tests/fixtures/chat-loop-scene.sh"`.
#
# Each turn replays frames written for it here, as Claude Code 2.1.325 streams
# them, with times taken from the clock when the turn is sent:
#
#   1  CronCreate: a job that checks CI every 10 minutes, then the reply.
#      Shots: loop-footer (the footer's mark), loop-details (the mark opened).
#   2  ScheduleWakeup: a self-paced loop's wakeup in 20 minutes, on top.
#      Shots: loop-several, loop-several-details.
#   3  The prompt Stop all sends: the turn holds, then cancels both with
#      CronDelete and ScheduleWakeup's stop.
#      Shots: loop-stopping (while it holds), loop-stopped (once both are gone).
#
# Between 2 and 3 a second conversation opens in a channel of its own, which
# hides the looping one: loop-sidebar shows the looping channel's row, and
# loop-sidebar-tooltip its mark's tooltip.
#
# With the argument `worktrees`, the scene instead leaves two such chats
# outside every channel: a CronCreate job in a linked worktree, `ci`, and a
# ScheduleWakeup loop in the project's own checkout. Once both are read:
# worktree-loop-panes (their pane rows, as checkouts start hidden) and
# worktree-loop-pane-tooltip; then, with checkouts shown,
# worktree-loop-sidebar (the checkout's row and the folded Worktrees row),
# worktree-loop-checkout-tooltip, worktree-loop-expanded (the linked
# worktree's row), worktree-loop-tooltip, and worktree-loop-project (the
# folded project's header).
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
    "$ne" shot "$1" >/dev/null && log "shot $1" || log "shot failed: $1"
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
# Clicks the text run matching $1.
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
send() {
    local at
    at=$(locate 'Message \[entry\]')
    [ -n "$at" ] || { log "no composer"; return 1; }
    "$ne" drive click "$at" >/dev/null 2>&1
    "$ne" drive type "$1" >/dev/null
    "$ne" drive key Return >/dev/null
}
ms() { echo $(($(date +%s) * 1000)); }
# The start of the next ten-minute mark after now, in milliseconds, with the
# fixed lag Claude Code gives a recurring job.
next_ten() { echo $((($(date +%s) / 600 + 1) * 600 * 1000 + 16600)); }

frames() { cat >"$config/fixture-frames.jsonl"; }
reply() { printf '%s\n' "$1" >"$config/fixture-reply.md"; }
# Hovers the end of the row whose accessible name matches $1, where its
# status sits, and shoots the tooltip as $2.
hover_end() {
    local at
    at=$("$ne" drive observe 2>/dev/null |
        sed -nE "s/^ *\[[at][0-9]+\] +([0-9]+), +([0-9]+) +([0-9]+)x([0-9]+) +$1.*$/\1 \2 \3 \4/p" |
        tail -1 | awk '{printf "%d,%d", $1 + $3 - 16, $2 + $4 / 2}')
    if [ -z "$at" ]; then
        log "not found: $1"
        return 1
    fi
    "$ne" drive hover "$at" >/dev/null 2>&1
    sleep 2
    "$ne" shot "$2" >/dev/null && log "shot $2" || log "shot failed: $2"
}

mkdir -p "$config"

if [ "${1:-}" = worktrees ]; then
    # Made before the project opens, so its first read lists the worktree.
    [ -e "$fixture/project-ci" ] ||
        git -C "$fixture/project" worktree add --quiet -B ci "$fixture/project-ci" ||
        log "worktree add failed"
    frames <<EOF
{"type":"assistant","uuid":"loop-cron-@TURN@","message":{"id":"loop-cron-@TURN@","role":"assistant","content":[{"type":"tool_use","id":"toolu_cron_@TURN@","name":"CronCreate","input":{"cron":"*/10 * * * *","prompt":"Check the CI run for main and fix what fails.","recurring":true}}]}}
{"type":"user","uuid":"loop-cron-result-@TURN@","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_cron_@TURN@","content":"Scheduled recurring job 4cdd16d5 (Every 10 minutes). Session-only (not written to disk, dies when Claude exits). Auto-expires after 7 days."}]},"tool_use_result":{"id":"4cdd16d5","humanSchedule":"Every 10 minutes","recurring":true,"durable":false,"nextFireAt":$(next_ten)}}
EOF
    reply "I'll check the CI run every 10 minutes and fix what fails."
    printf '%s\n' 1 >"$config/fixture-first-turn-seconds"
    "$ne" cli project open "$fixture/project" >/dev/null 2>&1 || log "project open failed"
    sleep 2
    "$ne" cli --json agent spawn --provider claude --model haiku --surface chat \
        --worktree "$fixture/project-ci" --prompt 'Check CI every 10 minutes and fix what fails.' \
        >/dev/null || log "spawn in the worktree failed"
    # Each turn reads the frames as it starts, so the next chat waits for
    # its own until this one has answered.
    sleep 15
    frames <<EOF
{"type":"assistant","uuid":"loop-wake-@TURN@","message":{"id":"loop-wake-@TURN@","role":"assistant","content":[{"type":"tool_use","id":"toolu_wake_@TURN@","name":"ScheduleWakeup","input":{"delaySeconds":1200,"reason":"waiting for the release build","prompt":"<<autonomous-loop-dynamic>>"}}]}}
{"type":"user","uuid":"loop-wake-result-@TURN@","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_wake_@TURN@","content":"Wakeup scheduled."}]},"tool_use_result":{"scheduledFor":$(($(ms) + 1200 * 1000)),"clampedDelaySeconds":1200,"wasClamped":false}}
EOF
    reply "I'll look at the release build again in 20 minutes."
    "$ne" cli --json agent spawn --provider claude --model haiku --surface chat \
        --worktree "$fixture/project" --prompt 'Keep an eye on the release build.' \
        >/dev/null || log "spawn in the checkout failed"
    sleep 15
    rm -f "$config/fixture-frames.jsonl"
    # Both turns have ended: nothing is working, and before the change
    # nothing says either chat will run again once each is read.
    wait_for 'Open pane' 20
    press 'Open pane Keep an eye'
    press 'Open pane [^,]*ci'
    shot worktree-loop-panes
    hover_end 'Open pane Keep an eye' worktree-loop-pane-tooltip
    press 'Show checkouts'
    wait_for 'Open worktree' 10
    shot worktree-loop-sidebar
    hover_end 'Open worktree [^,]*, main,' worktree-loop-checkout-tooltip
    press 'Expand Worktrees'
    shot worktree-loop-expanded
    hover_end 'Open worktree [^,]*, ci,' worktree-loop-tooltip
    press 'Collapse project project'
    shot worktree-loop-project
    exit 0
fi
frames <<EOF
{"type":"assistant","uuid":"loop-cron-@TURN@","message":{"id":"loop-cron-@TURN@","role":"assistant","content":[{"type":"tool_use","id":"toolu_cron_@TURN@","name":"CronCreate","input":{"cron":"*/10 * * * *","prompt":"Check the CI run for main and fix what fails.","recurring":true}}]}}
{"type":"user","uuid":"loop-cron-result-@TURN@","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_cron_@TURN@","content":"Scheduled recurring job 4cdd16d5 (Every 10 minutes). Session-only (not written to disk, dies when Claude exits). Auto-expires after 7 days."}]},"tool_use_result":{"id":"4cdd16d5","humanSchedule":"Every 10 minutes","recurring":true,"durable":false,"nextFireAt":$(next_ten)}}
EOF
reply "I'll check the CI run every 10 minutes and fix what fails."
# The fixture holds a conversation's first turn until this many seconds pass.
printf '%s\n' 1 >"$config/fixture-first-turn-seconds"

"$ne" cli project open "$fixture/project" >/dev/null 2>&1 || log "project open failed"
sleep 2
"$ne" cli --json agent spawn --provider claude --model haiku --surface chat \
    --repository "$fixture/project" --prompt 'Check CI every 10 minutes and fix what fails.' \
    >/dev/null || log "spawn failed"
# The conversation opens from its channel's row in the sidebar once its turn
# has answered.
opened=
for _ in $(seq 20); do
    sleep 4
    "$ne" drive hover 1,1 >/dev/null 2>&1
    row=$(locate 'Open channel Check CI')
    [ -n "$row" ] || continue
    "$ne" drive click "$row" >/dev/null 2>&1
    sleep 3
    # The reply, which the sidebar row's title does not share.
    "$ne" drive observe 2>/dev/null | grep -qE 'check the CI run|the CI run every' || continue
    opened=1
    break
done
if [ -z "$opened" ]; then
    "$ne" shot loop-did-not-open >/dev/null 2>&1
    log "the conversation did not open"
    exit 1
fi

# The inspector leaves the chat a narrow pane; without it the footer has
# room to say what is scheduled.
if "$ne" drive observe 2>/dev/null | grep -q 'Source control'; then
    "$ne" drive key alt+i >/dev/null 2>&1
    sleep 2
fi
shot loop-footer
press 'Scheduled: ' && wait_for 'turns by itself' 10
shot loop-details
"$ne" drive key Escape >/dev/null 2>&1
sleep 1

frames <<EOF
{"type":"assistant","uuid":"loop-wake-@TURN@","message":{"id":"loop-wake-@TURN@","role":"assistant","content":[{"type":"tool_use","id":"toolu_wake_@TURN@","name":"ScheduleWakeup","input":{"delaySeconds":1200,"reason":"waiting for the release build","prompt":"<<autonomous-loop-dynamic>>"}}]}}
{"type":"user","uuid":"loop-wake-result-@TURN@","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_wake_@TURN@","content":"Wakeup scheduled."}]},"tool_use_result":{"scheduledFor":$(($(ms) + 1200 * 1000)),"clampedDelaySeconds":1200,"wasClamped":false}}
EOF
reply "I'll look at the release build again in 20 minutes."
send 'Also keep an eye on the release build.'
wait_for 'release build again' 30
shot loop-several
press 'Scheduled: ' && wait_for 'Stop all' 10
shot loop-several-details
"$ne" drive key Escape >/dev/null 2>&1
sleep 1

# A second conversation, in a channel of its own, hides the looping one: its
# channel's row still says the chat runs again by itself.
rm -f "$config/fixture-frames.jsonl"
reply "The release notes are drafted."
"$ne" cli --json agent spawn --provider claude --model haiku --surface chat \
    --repository "$fixture/project" --prompt 'Draft the release notes.' \
    >/dev/null || log "second spawn failed"
for _ in $(seq 20); do
    sleep 4
    "$ne" drive hover 1,1 >/dev/null 2>&1
    row=$(locate 'Open channel Draft the release')
    [ -n "$row" ] || continue
    "$ne" drive click "$row" >/dev/null 2>&1
    sleep 3
    "$ne" drive observe 2>/dev/null | grep -qE 'release notes are drafted' && break
done
shot loop-sidebar
# The row's end, where its mark sits.
loop_row=$("$ne" drive observe 2>/dev/null |
    sed -nE 's/^ *\[[at][0-9]+\] +([0-9]+), +([0-9]+) +([0-9]+)x([0-9]+) +Open channel Check CI.*$/\1 \2 \3 \4/p' |
    tail -1 | awk '{printf "%d,%d", $1 + $3 - 16, $2 + $4 / 2}')
if [ -n "$loop_row" ]; then
    "$ne" drive hover "$loop_row" >/dev/null 2>&1
    sleep 2
    "$ne" shot loop-sidebar-tooltip >/dev/null && log "shot loop-sidebar-tooltip"
else
    log "not found: the looping channel's row"
fi
press 'Open channel Check CI'
wait_for 'release build again' 10
press 'Scheduled: ' && wait_for 'Stop all' 10

frames <<'EOF'
{"_sleep":25}
{"type":"assistant","uuid":"loop-stop-@TURN@","message":{"id":"loop-stop-@TURN@","role":"assistant","content":[{"type":"tool_use","id":"toolu_delete_@TURN@","name":"CronDelete","input":{"id":"4cdd16d5"}},{"type":"tool_use","id":"toolu_unwake_@TURN@","name":"ScheduleWakeup","input":{"stop":true}}]}}
{"type":"user","uuid":"loop-delete-result-@TURN@","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_delete_@TURN@","content":"Cancelled job 4cdd16d5."}]},"tool_use_result":{"id":"4cdd16d5"}}
{"type":"user","uuid":"loop-unwake-result-@TURN@","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_unwake_@TURN@","content":"Loop stopped."}]},"tool_use_result":{"stopped":true,"cancelledWakeups":1}}
EOF
reply "Both are cancelled; nothing else is scheduled."
press 'Stop all'
shot loop-stopping
wait_for 'nothing else is scheduled' 30
"$ne" drive key Escape >/dev/null 2>&1
shot loop-stopped
rm -f "$config/fixture-frames.jsonl"
