#!/bin/bash
# Two Claude conversations that worked to a to-do list, reopened, for native
# evidence of which plan a reopened conversation pins and of reading a step
# the card cuts short. Offline: the synthetic provider replays
# plan-reopen-scene/frames.jsonl, Claude Code 2.1.325's task calls as
# plan-card-scene records them, with one step far too long for two lines.
#
# Run on the build host with CAGENTS_EVIDENCE_TASK naming a native-evidence
# task. `prepare` writes both conversations in a session; a new session that
# keeps that state starts a fresh daemon, which reopens them from their saved
# history for `shots`:
#
#   scripts/native-evidence start SIDE --width 1200
#   tests/fixtures/plan-reopen-scene.sh prepare
#   scripts/native-evidence stop
#   scripts/native-evidence start SIDE --width 1200 --keep-state
#   tests/fixtures/plan-reopen-scene.sh shots
#
# From a cagents session, give `scripts/native-evidence --remote fw16 pair
# --width 1200` a steps file of the last four lines, running the scene as
# `CAGENTS_EVIDENCE_TASK=$task "$tool/tests/fixtures/plan-reopen-scene.sh"`
# and native-evidence as `evidence`, with `"$SIDE"` for the side.
#
#   Invoice rounding   the plan was written in its last turn, which ended with
#                      steps left
#   Export cleanup     the same plan, then one more turn that left it alone
#
# Shots, with the side's prefix as native-evidence does:
#
#   reopen-last-turn     Invoice rounding, reopened
#   reopen-hover-fits    the pointer resting on a step that fits its lines
#   reopen-hover-cut     the pointer resting on the step cut at two lines
#   reopen-earlier-turn  Export cleanup, reopened
set -euo pipefail
. "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
require_fixture_home CLAUDE_CONFIG_DIR "$CAGENTS_EVIDENCE_TASK/fixture/home/.claude"

scene=${1:?usage: plan-reopen-scene.sh prepare|shots}
here=$(cd -- "$(dirname -- "$0")" && pwd)
evidence() { "${CAGENTS_EVIDENCE_TOOL:-$here/../../scripts/native-evidence}" "$@"; }
: "${CAGENTS_EVIDENCE_TASK:?name a native-evidence task}"
fixture=$CAGENTS_EVIDENCE_TASK/fixture
config=$fixture/home/.claude
project=$fixture/home/project
case $scene in
    prepare | shots) ;;
    *) printf 'plan-reopen-scene: unknown scene: %s\n' "$scene" >&2; exit 2 ;;
esac

# Never create a provider directory except inside an existing evidence fixture.
[ -d "$fixture/bin" ] && [ -d "$project/.git" ] && [ -d "$config" ] || {
    printf '%s\n' 'plan-reopen-scene: start native-evidence first' >&2
    exit 2
}

log() { printf '== %s %s %s\n' "$(date +%T)" "$scene" "$*"; }

# The centre of the last text run on screen matching the extended regular
# expression $1, as X,Y.
find_text() {
    { evidence drive observe 2>/dev/null || :; } | { grep -E -- "$1" || :; } | tail -1 |
        sed -E 's/^ *\[t[0-9]+\] +([0-9]+), +([0-9]+) +([0-9]+)x([0-9]+).*/\1 \2 \3 \4/' |
        awk '{printf "%d,%d", $1 + $3 / 2, $2 + $4 / 2}'
}

shot() {
    evidence drive hover 1,1 >/dev/null
    sleep 1
    evidence shot "reopen-$1" >/dev/null && log "shot $1" || log "shot failed: $1"
}

# Open the channel titled $1 from the command palette. A session that has
# only just started can miss the first shortcut, and text recognition reads
# the palette's placeholder or an entry, depending on the theme.
open_channel() {
    local opened=false words
    for _ in 1 2 3 4 5; do
        evidence drive key ctrl+shift+p >/dev/null
        for words in 'Search commands' 'Open settings'; do
            if evidence drive wait "$words" --timeout 3 >/dev/null 2>&1; then
                opened=true
                break
            fi
        done
        [ "$opened" = true ] && break
        # Close a palette that opened too late to be seen before trying again.
        evidence drive key Escape >/dev/null
        sleep 2
    done
    [ "$opened" = true ] || { log 'the command palette did not open'; return 1; }
    evidence drive type "# $1" >/dev/null
    evidence drive key Return >/dev/null
    sleep 3
}

# Start a conversation on `prompt` in a channel titled `title`, its first turn
# replaying the frames, and print its agent ID.
converse() {
    local title=$1 prompt=$2 channel
    cp "$here/plan-reopen-scene/frames.jsonl" "$config/fixture-frames.jsonl"
    channel=$(evidence cli --json channel spawn --repository "$project" --title "$title" |
        /usr/bin/python3 -c 'import json,sys; print(json.load(sys.stdin)["data"]["channel"]["id"])')
    evidence cli --json agent spawn --provider claude --model haiku --surface chat \
        --repository "$project" --channel "$channel" --prompt "$prompt" |
        /usr/bin/python3 -c 'import json,sys; print(json.load(sys.stdin)["data"]["agent"]["id"])'
}

if [ "$scene" = prepare ]; then
    evidence cli project open "$project" >/dev/null 2>&1 || log 'project open failed'
    # Each conversation's first turn ends by itself, as real work does.
    printf '1\n' >"$config/fixture-first-turn-seconds"
    printf '%s\n' 'The total now rounds once. The tax export check and the changelog are next.' \
        >"$config/fixture-reply.md"
    current=$(converse 'Invoice rounding' 'Fix the invoice rounding drift.')
    evidence cli agent wait "$current" --timeout 120 >/dev/null || log 'Invoice rounding did not settle'
    earlier=$(converse 'Export cleanup' 'Fix the export rounding drift.')
    evidence cli agent wait "$earlier" --timeout 120 >/dev/null || log 'Export cleanup did not settle'
    # The next turn is about something else and leaves the plan alone.
    rm -f "$config/fixture-frames.jsonl"
    printf '%s\n' 'The export uses the ledger’s rounding already, so nothing else changes there.' \
        >"$config/fixture-reply.md"
    evidence cli agent send "$earlier" 'Does the export need its own rounding?' >/dev/null
    evidence cli agent wait "$earlier" --timeout 120 >/dev/null || log 'the follow-up did not settle'
    open_channel 'Invoice rounding'
    shot prepared
    exit 0
fi

open_channel 'Invoice rounding'
evidence drive wait 'Fix the invoice rounding drift' --timeout 30 >/dev/null 2>&1 ||
    log 'Invoice rounding did not open'
sleep 3
shot last-turn
at=$(find_text 'tax export still matches')
if [ -n "$at" ]; then
    evidence drive hover "$at" >/dev/null
    sleep 2
    evidence shot reopen-hover-fits >/dev/null && log 'shot hover-fits'
else
    log 'the step that fits was not found'
fi
evidence drive hover 1,1 >/dev/null
sleep 1
at=$(find_text 'Round once at the invoice total')
if [ -n "$at" ]; then
    evidence drive hover "$at" >/dev/null
    sleep 2
    evidence shot reopen-hover-cut >/dev/null && log 'shot hover-cut'
else
    log 'the cut step was not found'
fi
open_channel 'Export cleanup'
evidence drive wait 'Does the export need its own rounding' --timeout 30 >/dev/null 2>&1 ||
    log 'Export cleanup did not open'
sleep 3
shot earlier-turn
