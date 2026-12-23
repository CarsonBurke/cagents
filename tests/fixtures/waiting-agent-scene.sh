#!/bin/bash
# A Claude conversation whose background agent, "Review restart safety",
# reports that it is waiting on its own background work, for native evidence
# of how the app reads an agent's text notices.
#
# Run from a checkout on the build host, with CAGENTS_EVIDENCE_TASK naming a
# scripts/native-evidence task (see "Native evidence" in docs/development.md),
# inside a ready session:
#
#   scripts/native-evidence start before --width 1200
#   tests/fixtures/waiting-agent-scene.sh states   # or stop, narrow, board or command
#   scripts/native-evidence stop
#
# Each scene starts a synthetic Claude agent (tests/fixtures/chat-composer-claude.sh)
# whose first turn starts the agent in the background and ends, opens its
# conversation, then sends one prompt per step. Before each prompt it writes
# the step's frames from waiting-agent-scene/ as the provider's
# fixture-frames.jsonl, so that turn delivers the step's notice:
#
#   waiting    the agent is waiting on its own background work (Claude Code
#              2.1.317's wording; 2.1.296's is recorded in claude-*-waiting-*)
#   resumed    a notice without a status: the agent was resumed
#   finished   a repeated waiting notice, then the final one
#   failed     a failure notice after the final one
#   elsewhere  a second agent is resumed by another agent
#
# Scenes, each shooting with the side's prefix as native-evidence does:
#
#   states  waiting-card, waiting-tab, resumed-working, finished,
#           failed-after-finished and resumed-elsewhere
#   stop    waiting-tab, then Stop on that tab: stopped-tab and
#           stopped-conversation. The fixture answers the stop as Claude
#           Code does for a waiting agent: a killed patch and no notice.
#   narrow  narrow-waiting-card and narrow-waiting-tab
#   board   waiting-card, waiting-tab and waiting-board, then finished-card
#           and finished-board: the conversation, with its sidebar row and
#           tab, and the Work board, while the agent waits on its background
#           work and once it has reported back
#   command running-card and running-board, then ended-card and ended-board:
#           the lead itself starts a build in the background and ends its
#           turn, then hears that the build ended
#
# A step that does not show its reply within 25 seconds is logged and the
# scene goes on, so a missing state is visible in the log and the shot.
# If opening the conversation fails, the scene saves an observation in logs/
# and an open-failed shot before exiting.
set -u
. "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
require_fixture_home CLAUDE_CONFIG_DIR "$CAGENTS_EVIDENCE_TASK/fixture/home/.claude"

scene=${1:?usage: waiting-agent-scene.sh states|stop|narrow|board|command}
case $scene in
    states|stop|narrow|board|command) ;;
    *)
        printf '%s\n' 'usage: waiting-agent-scene.sh states|stop|narrow|board|command' >&2
        exit 2
        ;;
esac
here=$(cd "$(dirname "$0")" && pwd)
frames=$here/waiting-agent-scene
ne=$here/../../scripts/native-evidence
: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"
fixture=$CAGENTS_EVIDENCE_TASK/fixture
config=$fixture/home/.claude
# The fresh fixture starts with the default expanded Projects sidebar.
sidebar_width=260

log() { printf '== %s %s %s\n' "$(date +%T)" "$scene" "$*"; }
# The centre of the last observed text run whose text matches the extended
# regular expression $1, as X,Y.
locate() {
    "$ne" drive observe 2>/dev/null | grep -E -- "$1" | tail -1 |
        sed -E 's/^ *\[t[0-9]+\] +([0-9]+), +([0-9]+) +([0-9]+)x([0-9]+).*/\1 \2 \3 \4/' |
        awk '{printf "%d,%d", $1 + $3 / 2, $2 + $4 / 2}'
}
click() {
    local at
    at=$(locate "$1")
    if [ -z "$at" ]; then
        log "not found: $1"
        return 1
    fi
    "$ne" drive click "$at" >/dev/null 2>&1
    sleep 2
}
# Return "ready" once the launch reply appears in the conversation, or the
# coordinates of the channel row to open it. OCR can split both the title
# and the reply.
conversation_target() {
    jq -r --argjson width "$sidebar_width" '
        ($width * (.output.scale // 1)) as $sidebar_edge |
        if any(.runs[]?; .x >= $sidebar_edge and (.text | test("\\bfinishes\\b"; "i"))) then
            "ready"
        else
            first(.runs[]? | select(
                .x + .width <= $sidebar_edge and .enabled != false and
                (.text | test("\\b(Check|New channel)\\b"; "i"))
            ) | "\((.x + .width / 2) | floor),\((.y + .height / 2) | floor)")
        end'
}
shot() {
    "$ne" drive hover 1,1 >/dev/null 2>&1
    sleep 1
    "$ne" shot "$1" >/dev/null && log "shot $1" || log "shot failed: $1"
}
# A narrow window can hide the hint. In that case use a point left of centre
# and above the footer, inside the input and clear of Stop.
find_composer() {
    local observed=$1
    composer=$(jq -r --argjson width "$sidebar_width" '
        (.output.scale // 1) as $scale |
        last(.runs[]? | select(.x >= ($width * $scale) and (.text | startswith("Message"))) |
            "\((.x + .width / 2) | floor),\((.y + .height / 2) | floor)") //
        (.window.size | select(. != null) |
            "\((.[0] * 0.45 * $scale) | floor),\(((.[1] - 86) * $scale) | floor)")
    ' <<<"$observed")
}
# The Work board, from the command palette, shot as NAME; closing it again
# returns to the conversation.
board() {
    local opened=false
    for _ in 1 2 3; do
        "$ne" drive key ctrl+shift+p >/dev/null 2>&1
        # The palette's field no longer names commands, and its placeholder
        # is no accessible name; its commands are listed beneath it.
        if "$ne" drive wait 'Open settings' --timeout 5 >/dev/null 2>&1 ||
            "$ne" drive wait 'Search commands' --timeout 1 >/dev/null 2>&1; then
            opened=true
            break
        fi
        "$ne" drive key Escape >/dev/null 2>&1
        sleep 1
    done
    if [ "$opened" != true ]; then
        log "the command palette did not open"
        return 1
    fi
    "$ne" drive type 'Open Work board' >/dev/null 2>&1
    "$ne" drive key Return >/dev/null 2>&1
    # The board's first scan reads every checkout; its first column is
    # Active. Close only a board that came up: anything else focused would
    # be the conversation.
    if ! "$ne" drive wait 'Active' --timeout 30 >/dev/null 2>&1; then
        log "the Work board did not load"
        shot "$1"
        return 1
    fi
    sleep 4
    shot "$1"
    "$ne" drive key ctrl+w >/dev/null 2>&1
    sleep 2
    find_composer "$("$ne" drive --json observe 2>/dev/null)"
}
# step FRAMES PROMPT REPLY: send PROMPT on a turn that delivers FRAMES.
step() {
    cp "$frames/$1.jsonl" "$config/fixture-frames.jsonl"
    printf '%s\n' "$3" >"$config/fixture-reply.md"
    "$ne" drive click "$composer" >/dev/null 2>&1
    "$ne" drive type "$2" >/dev/null 2>&1
    "$ne" drive key Return >/dev/null 2>&1
    # Text recognition can split a line, so wait on the reply's last words.
    "$ne" drive wait "$(printf '%s' "$3" | awk '{print $(NF - 1), $NF}')" --timeout 25 >/dev/null 2>&1 || log "reply not seen: $3"
    sleep 3
}

mkdir -p "$config"
launch=launch
[ "$scene" = command ] && launch=command-launch
cp "$frames/$launch.jsonl" "$config/fixture-frames.jsonl"
: >"$config/fixture-reply.md"
# The agent starts in the fixture's project, which a fresh fixture has not
# opened yet; opening it again changes nothing.
"$ne" cli project open "$fixture/home/project" >/dev/null 2>&1 || log "project open failed"
sleep 2
"$ne" cli --json agent spawn --provider claude --model haiku --surface chat \
    --repository "$fixture/home/project" --prompt 'Check the retry limits.' >/dev/null ||
    log "spawn failed"
# Wait for the launch reply before sending the first scripted follow-up.
composer=
open_attempts=8
for ((attempt = 0; attempt <= open_attempts; attempt++)); do
    sleep 4
    "$ne" drive hover 1,1 >/dev/null 2>&1
    sleep 1
    observed=$("$ne" drive --json observe 2>/dev/null) || continue
    target=$(conversation_target <<<"$observed") || continue
    if [ "$target" = ready ]; then
        find_composer "$observed"
        [ -z "$composer" ] || break
    elif [ -n "$target" ] && [ "$attempt" -lt "$open_attempts" ]; then
        "$ne" drive click "$target" >/dev/null 2>&1
        sleep 2
    fi
done
if [ -z "$composer" ]; then
    log "the agent's conversation did not open"
    observation_log=$CAGENTS_EVIDENCE_TASK/logs/$scene-open-failed.observe
    if "$ne" drive observe >"$observation_log" 2>&1; then
        log "saved observation to $observation_log"
    else
        log "observe failed. See $observation_log"
    fi
    "$ne" shot "$scene-open-failed" || log "could not save the open-failed shot"
    exit 1
fi

if [ "$scene" = command ]; then
    shot running-card
    board running-board
    step command-ended 'Is the build done?' 'The build passed.'
    shot ended-card
    board ended-board
    log done
    exit 0
fi

prefix=
[ "$scene" = narrow ] && prefix=narrow-
step waiting 'How is the review going?' 'Noted the interim report.'
[ "$scene" = stop ] || shot "${prefix}waiting-card"
click ' reviewer$'
shot "${prefix}waiting-tab"
case $scene in
    narrow) ;;
    stop)
        click ' Stop$'
        "$ne" drive wait 'Stopped' --timeout 15 >/dev/null 2>&1 || log "Stopped not seen"
        shot stopped-tab
        click ' Main$'
        shot stopped-conversation
        ;;
    board)
        click ' Main$'
        board waiting-board
        step finished 'Any result yet?' 'The reviewer reported back.'
        shot finished-card
        board finished-board
        ;;
    states)
        click ' Main$'
        step resumed 'Is it moving again?' 'The reviewer picked the work back up.'
        shot resumed-working
        step finished 'Any result yet?' 'The reviewer reported back.'
        shot finished
        step failed 'Anything changed?' 'The reviewer corrected its report.'
        shot failed-after-finished
        step elsewhere 'Trace the retry path.' 'The trace went to another agent.'
        shot resumed-elsewhere
        ;;
esac
log done
