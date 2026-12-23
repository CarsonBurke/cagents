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
#      Shots: loop-footer (the footer, with no mark by default), loop-details
#      (the inspector's Scheduled section).
#   2  ScheduleWakeup: a self-paced loop's wakeup in 20 minutes, on top.
#      Shots: loop-several, loop-several-details.
#   3  The prompt Stop all sends: the turn holds, then cancels both with
#      CronDelete and ScheduleWakeup's stop.
#      Shots: loop-stopping (while it holds), loop-stopped (once both are gone).
#
# With CAGENTS_LOOP_TOOLS=cagents, for a build where cagents keeps a native
# chat's schedule, turns 1 and 2 call cagents' own tools
# (mcp__cagents__CronCreate and mcp__cagents__ScheduleWakeup), which the
# fixture provider carries out through the daemon, and in step 3 Stop all is
# pressed while a turn of the person's own holds: cagents stops both at once
# and sends the agent nothing. Shots: loop-stopping (just after the press,
# the turn still under way), loop-stopped (once the turn has ended).
#
# With CAGENTS_LOOP_EXIT=1, the provider instead exits after 2: loop-exited
# (the footer), loop-exited-details (the inspector's Scheduled section) and,
# where cagents keeps the schedule, loop-exited-stopped after Stop all.
#
# With CAGENTS_LOOP_LATE=1, for a build where cagents keeps a native chat's
# schedule, the scene is instead a wakeup that comes due while a turn of the
# person's own holds for 12 minutes, past the 10 minutes after which a
# run that could not start used to lapse: loop-late-waiting (the inspector's
# Scheduled section, just before that turn ends) and loop-late-ran (once it
# has, and the wakeup has run if it still could), then loop-late-note (the
# run's row opened on its prompt). It takes about 14 minutes.
#
# With CAGENTS_LOOP_MISSED=1, for the same build, the agent sets a wakeup a
# minute ahead and then exits, as a crash does, so the wakeup comes due with
# no agent to run it: loop-missed (the footer's Missed control, once it shows),
# loop-missed-details (the inspector's Scheduled section), loop-missed-resumed
# (once the conversation is resumed, which runs nothing by itself) and
# loop-missed-ran (after Run now, the run with its note saying when it was
# due), then loop-missed-note (the run's row opened on its prompt). It takes
# about 4 minutes.
#
# With CAGENTS_LOOP_FOOTER=1, for a build where cagents keeps a native
# chat's schedule, the scene is instead what a chat on a loop shows by
# default: a job on `17,47 * * * *`, as /loop words half an hour:
# footer-loop (the footer and the transcript's closing line),
# footer-loop-closing (the closing line hovered, offering the Scheduled
# section), footer-loop-details (its row in the inspector's Scheduled section, opened)
# and footer-loop-cron (hovering how often it runs). A second chat's wakeup
# is then missed, as with CAGENTS_LOOP_MISSED: footer-missed. Back on the
# first, the footer's context menu shows its schedule: footer-menu, then
# footer-loop-shown. It takes about 4 minutes.
#
# Between 2 and 3 a second conversation opens in a channel of its own, which
# hides the looping one: loop-sidebar shows the looping channel's row, and
# loop-sidebar-tooltip its mark's tooltip.
#
# With the argument `worktrees`, the scene instead leaves a looping chat
# outside every channel, in the project's checkout. Opening a checkout's row
# files a new chat in a channel for it; once the project has no channel left,
# the workspace lands on the checkout's own view, and a conversation started
# there stays outside every channel. Once the CronCreate turn has answered:
# worktree-loop-sidebar (the checkout's row, with checkouts shown),
# worktree-loop-checkout-tooltip, worktree-loop-panes (its pane row, with
# checkouts hidden), worktree-loop-pane-tooltip, and worktree-loop-project
# (the collapsed project's header). It then reopens the project and proposes
# a plan, so worktree-attention-pane-tooltip shows the pane's attention mark.
# Pass the same next run timestamp in milliseconds as a second argument to
# `worktrees` when both captures should display the same time.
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
# Opens the inspector, where the Scheduled section sits, unless it is open:
# the footer keeps no mark of the schedule by default to press instead.
open_scheduled() {
    "$ne" drive observe 2>/dev/null | grep -q 'Source control' && return 0
    "$ne" drive key alt+i >/dev/null 2>&1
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
# The start of the next ten-minute mark at least $1 seconds (default 0)
# after now, in milliseconds, with the fixed lag Claude Code gives a
# recurring job.
next_ten() { echo $((($(date +%s) + ${1:-0}) / 600 * 600 * 1000 + 600000 + 16600)); }

frames() { cat >"$config/fixture-frames.jsonl"; }
reply() { printf '%s\n' "$1" >"$config/fixture-reply.md"; }
# Hovers the end of the row whose accessible name matches $1, where its
# status sits, and shoots the tooltip as $2. The optional offset from the
# row's right edge skips any badge drawn after the status.
hover_end() {
    local at
    at=$("$ne" drive observe 2>/dev/null |
        sed -nE "s/^ *\[[at][0-9]+\] +([0-9]+), +([0-9]+) +([0-9]+)x([0-9]+) +$1.*$/\1 \2 \3 \4/p" |
        tail -1 | awk -v offset="${3:-16}" '{printf "%d,%d", $1 + $3 - offset, $2 + $4 / 2}')
    if [ -z "$at" ]; then
        log "not found: $1"
        return 1
    fi
    "$ne" drive hover "$at" >/dev/null 2>&1
    sleep 2
    "$ne" shot "$2" >/dev/null || { log "shot failed: $2"; return 1; }
    log "shot $2"
}

# Opens the conversation from its channel's row in the sidebar, matching
# $1, once its turn has answered with text matching $2, which the row's title
# does not share.
open_conversation() {
    for _ in $(seq 20); do
        sleep 4
        "$ne" drive hover 1,1 >/dev/null 2>&1
        local row
        row=$(locate "$1")
        [ -n "$row" ] || continue
        "$ne" drive click "$row" >/dev/null 2>&1
        sleep 3
        "$ne" drive observe 2>/dev/null | grep -qE -- "$2" && return 0
    done
    "$ne" shot loop-did-not-open >/dev/null 2>&1
    log "the conversation did not open"
    return 1
}

mkdir -p "$config"
owned=false
[ "${CAGENTS_LOOP_TOOLS:-}" != cagents ] || owned=true

if [ "${CAGENTS_LOOP_LATE:-}" = 1 ]; then
    # The agent sets a wakeup for a minute and a half from now.
    frames <<'EOF'
{"type":"assistant","uuid":"loop-wake-@TURN@","message":{"id":"loop-wake-@TURN@","role":"assistant","content":[{"type":"tool_use","id":"toolu_wake_@TURN@","name":"mcp__cagents__ScheduleWakeup","input":{"delaySeconds":90,"reason":"waiting for the release build","prompt":"/loop keep an eye on the release build"}}]}}
EOF
    reply "The release build is still running."
    printf '%s\n' 1 >"$config/fixture-first-turn-seconds"
    "$ne" cli project open "$fixture/home/project" >/dev/null 2>&1 || log "project open failed"
    sleep 2
    "$ne" cli --json agent spawn --provider claude --model haiku --surface chat \
        --repository "$fixture/home/project" --prompt 'Keep an eye on the release build.' \
        >/dev/null || log "spawn failed"
    open_conversation 'Open channel Keep an eye' 'release build is still running' || exit 1
    set_at=$(date +%s)
    if "$ne" drive observe 2>/dev/null | grep -q 'Source control'; then
        "$ne" drive key alt+i >/dev/null 2>&1
        sleep 2
    fi
    # A turn of the person's own then holds past the wakeup's time, and 10
    # minutes beyond it. The fixture has read its frames once it starts.
    frames <<'EOF'
{"_sleep":720}
EOF
    send 'Wait for the release build to finish.'
    sleep 8
    rm -f "$config/fixture-frames.jsonl"
    open_scheduled && wait_for 'Stop all' 10
    # Just before the turn ends, past when the wakeup, due for over 10
    # minutes, used to lapse.
    sleep $((set_at + 705 - $(date +%s)))
    shot loop-late-waiting
    # The turn ends, and what still waits runs as the next turn.
    wait_for 'Scheduled wakeup' 60
    sleep 5
    shot loop-late-ran
    # The run's row opens on the prompt it was sent, note and all.
    press 'Scheduled wakeup' && shot loop-late-note
    exit 0
fi

if [ "${CAGENTS_LOOP_MISSED:-}" = 1 ]; then
    # The agent sets a wakeup for a minute from now.
    frames <<'EOF'
{"type":"assistant","uuid":"loop-wake-@TURN@","message":{"id":"loop-wake-@TURN@","role":"assistant","content":[{"type":"tool_use","id":"toolu_wake_@TURN@","name":"mcp__cagents__ScheduleWakeup","input":{"delaySeconds":60,"reason":"waiting for the release build","prompt":"/loop keep an eye on the release build"}}]}}
EOF
    reply "The release build is still running."
    printf '%s\n' 1 >"$config/fixture-first-turn-seconds"
    "$ne" cli project open "$fixture/home/project" >/dev/null 2>&1 || log "project open failed"
    sleep 2
    "$ne" cli --json agent spawn --provider claude --model haiku --surface chat \
        --repository "$fixture/home/project" --prompt 'Keep an eye on the release build.' \
        >/dev/null || log "spawn failed"
    open_conversation 'Open channel Keep an eye' 'release build is still running' || exit 1
    set_at=$(date +%s)
    if "$ne" drive observe 2>/dev/null | grep -q 'Source control'; then
        "$ne" drive key alt+i >/dev/null 2>&1
        sleep 2
    fi
    # The provider then exits mid-turn, before the wakeup comes due.
    frames <<'EOF'
{"_exit":1,"_once":true}
EOF
    send 'Wrap up for today.'
    sleep 8
    # The wakeup comes due a minute after it was set, and what came due
    # while the agent had exited waits for the reader.
    wait_for 'Missed at' 150
    shot loop-missed
    press 'Missed at' || open_scheduled
    wait_for 'Discard' 10
    shot loop-missed-details
    "$ne" drive key alt+i >/dev/null 2>&1
    sleep 1
    # Resuming runs nothing by itself.
    rm -f "$config/fixture-frames.jsonl"
    reply "The release build passed."
    press 'Resume conversation'
    sleep 15
    shot loop-missed-resumed
    # Run now a couple of minutes after the wakeup's time, so its note says
    # how late it runs; within a minute a run counts as on time.
    wait=$((set_at + 200 - $(date +%s)))
    [ "$wait" -le 0 ] || sleep "$wait"
    press 'Run .* now'
    wait_for 'release build passed' 30
    sleep 3
    shot loop-missed-ran
    press 'Scheduled wakeup' && shot loop-missed-note
    exit 0
fi

if [ "${CAGENTS_LOOP_FOOTER:-}" = 1 ]; then
    frames <<'EOF'
{"type":"assistant","uuid":"loop-cron-@TURN@","message":{"id":"loop-cron-@TURN@","role":"assistant","content":[{"type":"tool_use","id":"toolu_cron_@TURN@","name":"mcp__cagents__CronCreate","input":{"cron":"17,47 * * * *","prompt":"Check the CI run for main and fix what fails.","recurring":true}}]}}
EOF
    reply "I'll check the CI run every half hour and fix what fails."
    printf '%s\n' 1 >"$config/fixture-first-turn-seconds"
    "$ne" cli project open "$fixture/home/project" >/dev/null 2>&1 || log "project open failed"
    sleep 2
    "$ne" cli --json agent spawn --provider claude --model haiku --surface chat \
        --repository "$fixture/home/project" --prompt 'Check CI every half hour and fix what fails.' \
        >/dev/null || log "spawn failed"
    open_conversation 'Open channel Check CI' 'the CI run every' || exit 1
    rm -f "$config/fixture-frames.jsonl"
    # The inspector, open, leaves the footer a narrow pane.
    if "$ne" drive observe 2>/dev/null | grep -q 'Source control'; then
        "$ne" drive key alt+i >/dev/null 2>&1
        sleep 2
    fi
    shot footer-loop
    # The closing line says when it runs again; hovering it offers the way
    # to the inspector's Scheduled section.
    closing=$(locate 'runs again')
    if [ -n "$closing" ]; then
        "$ne" drive hover "$closing" >/dev/null 2>&1
        sleep 2
        "$ne" shot footer-loop-closing >/dev/null && log "shot footer-loop-closing"
    else
        log "not found: the closing line"
    fi
    press 'Show what is scheduled' || "$ne" drive key alt+i >/dev/null 2>&1
    wait_for 'Check the CI run' 10
    # The row itself, by its state: its Stop shares its title.
    press 'Check the CI run for main.*details hidden' && wait_for 'Runs ' 10
    shot footer-loop-details
    # How often it runs, opened, gives its cron on hover.
    at=$(locate 'Every 30 min|Repeats|17,47')
    if [ -n "$at" ]; then
        "$ne" drive hover "$at" >/dev/null 2>&1
        sleep 2
        "$ne" shot footer-loop-cron >/dev/null && log "shot footer-loop-cron"
    else
        log "not found: the row's cadence"
    fi
    "$ne" drive key alt+i >/dev/null 2>&1
    sleep 1

    # A second chat's wakeup comes due after its agent exits.
    frames <<'EOF'
{"type":"assistant","uuid":"loop-wake-@TURN@","message":{"id":"loop-wake-@TURN@","role":"assistant","content":[{"type":"tool_use","id":"toolu_wake_@TURN@","name":"mcp__cagents__ScheduleWakeup","input":{"delaySeconds":60,"reason":"waiting for the release build","prompt":"/loop keep an eye on the release build"}}]}}
EOF
    reply "The release build is still running."
    "$ne" cli --json agent spawn --provider claude --model haiku --surface chat \
        --repository "$fixture/home/project" --prompt 'Keep an eye on the release build.' \
        >/dev/null || log "second spawn failed"
    open_conversation 'Open channel Keep an eye' 'release build is still running' || exit 1
    if "$ne" drive observe 2>/dev/null | grep -q 'Source control'; then
        "$ne" drive key alt+i >/dev/null 2>&1
        sleep 2
    fi
    frames <<'EOF'
{"_exit":1,"_once":true}
EOF
    send 'Wrap up for today.'
    sleep 8
    wait_for 'Missed at' 150
    rm -f "$config/fixture-frames.jsonl"
    shot footer-missed

    # Back on the loop, the footer's context menu shows its schedule.
    press 'Open channel Check CI'
    wait_for 'the CI run every' 10
    if "$ne" drive observe 2>/dev/null | grep -q 'Source control'; then
        "$ne" drive key alt+i >/dev/null 2>&1
        sleep 2
    fi
    model=$(locate 'Fixture Claude')
    [ -n "$model" ] || { log "not found: the footer's model"; exit 1; }
    "$ne" drive click --button right "$model" >/dev/null 2>&1
    sleep 1
    "$ne" shot footer-menu >/dev/null && log "shot footer-menu"
    press '(^| )Schedule( \[.*)?$' || "$ne" drive key Escape >/dev/null 2>&1
    sleep 1
    shot footer-loop-shown
    exit 0
fi

if [ "${1:-}" = worktrees ]; then
    next_fire=${2:-$(next_ten 120)}
    if [[ ! $next_fire =~ ^[1-9][0-9]*$ ]]; then
        log "the next run must be a timestamp in milliseconds"
        exit 2
    fi
    printf '%s\n' 1 >"$config/fixture-first-turn-seconds"
    "$ne" cli project open "$fixture/home/project" >/dev/null 2>&1 || log "project open failed"
    sleep 2
    press 'Show worktrees'
    wait_for 'Open worktree' 10
    # The checkout's row opens a channel for it, with an empty chat; deleting
    # that channel leaves the project none, and the checkout's own view.
    press 'Open worktree [^,]*, main,'
    wait_for 'Delete channel main' 10
    press 'Delete channel main'
    press 'Delete channel \[button\]'
    wait_for 'New conversation' 10
    press 'New conversation \[button\]'
    wait_for 'Message \[entry\]' 10
    # Written as the turn is sent, so its next run is still ahead.
    frames <<EOF
{"type":"assistant","uuid":"loop-cron-@TURN@","message":{"id":"loop-cron-@TURN@","role":"assistant","content":[{"type":"tool_use","id":"toolu_cron_@TURN@","name":"CronCreate","input":{"cron":"*/10 * * * *","prompt":"Check the CI run for main and fix what fails.","recurring":true}}]}}
{"type":"user","uuid":"loop-cron-result-@TURN@","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_cron_@TURN@","content":"Scheduled recurring job 4cdd16d5 (Every 10 minutes). Session-only (not written to disk, dies when Claude exits). Auto-expires after 7 days."}]},"tool_use_result":{"id":"4cdd16d5","humanSchedule":"Every 10 minutes","recurring":true,"durable":false,"nextFireAt":$next_fire}}
EOF
    reply "I'll check the CI run every 10 minutes and fix what fails."
    send 'Check CI every 10 minutes and fix what fails.'
    wait_for 'the CI run every' 30
    rm -f "$config/fixture-frames.jsonl"
    # The turn has ended and the chat is read: before the change nothing on
    # these rows says the chat will run again.
    shot worktree-loop-sidebar
    hover_end 'Open worktree [^,]*, main,' worktree-loop-checkout-tooltip 35
    press 'Show worktrees'
    wait_for 'Open pane Check CI' 10
    shot worktree-loop-panes
    hover_end 'Open pane Check CI' worktree-loop-pane-tooltip || exit 1
    press 'Collapse project project' || exit 1
    shot worktree-loop-project || exit 1

    press 'Expand project project' || exit 1
    trap 'rm -f -- "$config/fixture-plan.md"' EXIT
    printf '%s\n' '# Review CI' '1. Inspect the failed checks.' >"$config/fixture-plan.md"
    send 'Propose a plan for investigating a failed check.' || exit 1
    wait_for 'Open pane Check CI.*with a plan to review' 30 || exit 1
    hover_end 'Open pane Check CI' worktree-attention-pane-tooltip
    exit $?
fi
if [ "$owned" = true ]; then
    frames <<'EOF'
{"type":"assistant","uuid":"loop-cron-@TURN@","message":{"id":"loop-cron-@TURN@","role":"assistant","content":[{"type":"tool_use","id":"toolu_cron_@TURN@","name":"mcp__cagents__CronCreate","input":{"cron":"*/10 * * * *","prompt":"Check the CI run for main and fix what fails.","recurring":true}}]}}
EOF
else
    frames <<EOF
{"type":"assistant","uuid":"loop-cron-@TURN@","message":{"id":"loop-cron-@TURN@","role":"assistant","content":[{"type":"tool_use","id":"toolu_cron_@TURN@","name":"CronCreate","input":{"cron":"*/10 * * * *","prompt":"Check the CI run for main and fix what fails.","recurring":true}}]}}
{"type":"user","uuid":"loop-cron-result-@TURN@","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_cron_@TURN@","content":"Scheduled recurring job 4cdd16d5 (Every 10 minutes). Session-only (not written to disk, dies when Claude exits). Auto-expires after 7 days."}]},"tool_use_result":{"id":"4cdd16d5","humanSchedule":"Every 10 minutes","recurring":true,"durable":false,"nextFireAt":$(next_ten)}}
EOF
fi
reply "I'll check the CI run every 10 minutes and fix what fails."
# The fixture holds a conversation's first turn until this many seconds pass.
printf '%s\n' 1 >"$config/fixture-first-turn-seconds"

"$ne" cli project open "$fixture/home/project" >/dev/null 2>&1 || log "project open failed"
sleep 2
"$ne" cli --json agent spawn --provider claude --model haiku --surface chat \
    --repository "$fixture/home/project" --prompt 'Check CI every 10 minutes and fix what fails.' \
    >/dev/null || log "spawn failed"
open_conversation 'Open channel Check CI' 'check the CI run|the CI run every' || exit 1

# The inspector leaves the chat a narrow pane, so the footer is shot without
# it. Alt+I toggles it: open for each look at its Scheduled section, then
# closed again.
if "$ne" drive observe 2>/dev/null | grep -q 'Source control'; then
    "$ne" drive key alt+i >/dev/null 2>&1
    sleep 2
fi
shot loop-footer
open_scheduled && wait_for 'repeats' 10
shot loop-details
"$ne" drive key alt+i >/dev/null 2>&1
sleep 1

if [ "$owned" = true ]; then
    frames <<'EOF'
{"type":"assistant","uuid":"loop-wake-@TURN@","message":{"id":"loop-wake-@TURN@","role":"assistant","content":[{"type":"tool_use","id":"toolu_wake_@TURN@","name":"mcp__cagents__ScheduleWakeup","input":{"delaySeconds":1200,"reason":"waiting for the release build","prompt":"/loop keep an eye on the release build"}}]}}
EOF
else
    frames <<EOF
{"type":"assistant","uuid":"loop-wake-@TURN@","message":{"id":"loop-wake-@TURN@","role":"assistant","content":[{"type":"tool_use","id":"toolu_wake_@TURN@","name":"ScheduleWakeup","input":{"delaySeconds":1200,"reason":"waiting for the release build","prompt":"<<autonomous-loop-dynamic>>"}}]}}
{"type":"user","uuid":"loop-wake-result-@TURN@","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_wake_@TURN@","content":"Wakeup scheduled."}]},"tool_use_result":{"scheduledFor":$(($(ms) + 1200 * 1000)),"clampedDelaySeconds":1200,"wasClamped":false}}
EOF
fi
reply "I'll look at the release build again in 20 minutes."
send 'Also keep an eye on the release build.'
wait_for 'release build again' 30
shot loop-several
open_scheduled && wait_for 'Stop all' 10
shot loop-several-details
"$ne" drive key alt+i >/dev/null 2>&1
sleep 1

if [ "${CAGENTS_LOOP_EXIT:-}" = 1 ]; then
    # The provider exits mid-turn, as a crash does. Claude Code's own
    # scheduler goes with it; what cagents keeps waits, paused, for the
    # agent to run again, and can still be stopped.
    frames <<'EOF'
{"_exit":1}
EOF
    send 'Wrap up for today.'
    sleep 8
    rm -f "$config/fixture-frames.jsonl"
    shot loop-exited
    open_scheduled
    shot loop-exited-details
    if [ "$owned" = true ]; then
        press 'Stop all'
        shot loop-exited-stopped
    fi
    exit 0
fi

# A second conversation, in a channel of its own, hides the looping one: its
# channel's row still says the chat runs again by itself.
rm -f "$config/fixture-frames.jsonl"
reply "The release notes are drafted."
"$ne" cli --json agent spawn --provider claude --model haiku --surface chat \
    --repository "$fixture/home/project" --prompt 'Draft the release notes.' \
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
open_scheduled && wait_for 'Stop all' 10

if [ "$owned" = true ]; then
    # A turn of the person's own holds while Stop all is pressed; cagents
    # stops both at once, and the agent is sent nothing.
    frames <<'EOF'
{"_sleep":30}
EOF
    reply "The release notes link is fixed."
    send 'Fix the release notes link.'
    # The turn holds for half a minute: press while it runs. A recurring job
    # that comes due first runs as a turn that holds the same way.
    sleep 2
    press 'Stop all'
    shot loop-stopping
    wait_for 'release notes link is fixed' 40
    shot loop-stopped
    rm -f "$config/fixture-frames.jsonl"
    exit 0
fi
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
shot loop-stopped
rm -f "$config/fixture-frames.jsonl"
