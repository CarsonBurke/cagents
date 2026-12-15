#!/bin/bash
# A Claude conversation that works to a to-do list, for native evidence of
# the pinned plan card in each state its step in hand can be in.
#
# Run from a checkout on the build host, with CAGENTS_EVIDENCE_TASK naming a
# scripts/native-evidence task (see "Native evidence" in docs/development.md),
# inside a ready session:
#
#   scripts/native-evidence start before --width 1200
#   tests/fixtures/plan-card-scene.sh states
#   scripts/native-evidence stop
#
# From a cagents session, give `scripts/native-evidence --remote fw16 pair` a
# steps file that runs it as `CAGENTS_EVIDENCE_TASK=$task
# "$tool/tests/fixtures/plan-card-scene.sh" states`.
#
# The conversation's first turn replays plan-card-scene/frames.jsonl, as
# Claude Code 2.1.325 streams it: four TaskCreate calls and the TaskUpdate
# calls that finish the first and start the second, which is too long for one
# line; then a Bash call running the tests. The replay holds there while
# the agent works, then asks permission to push and holds while it waits on
# the reader, who refuses it.
#
# Scenes, each shooting with the side's prefix as native-evidence does:
#
#   states    plan-working (the step in hand spins while the agent works),
#             plan-hover (the pointer over the card), plan-waiting (the
#             permission request open: the step in hand is pointed at),
#             plan-strip (the turn's strip of steps opened, where the
#             task tools' rows were drawn before) and plan-finished (the
#             turn answered with steps left: the step in hand stays pointed
#             at)
#   narrow    narrow-plan-working, for a session started at --width 900, the
#             narrowest window the app allows, where the long step wraps
#
# A state that does not appear within 30 seconds is logged and the scene goes
# on, so a missing state is visible in the log and the shot.
set -u
. "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
require_fixture_home CLAUDE_CONFIG_DIR "$CAGENTS_EVIDENCE_TASK/fixture/home/.claude"

scene=${1:?usage: plan-card-scene.sh states|narrow}
here=$(cd "$(dirname "$0")" && pwd)
ne=$here/../../scripts/native-evidence
: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"
fixture=$CAGENTS_EVIDENCE_TASK/fixture
config=$fixture/home/.claude
case $scene in
    states | narrow) ;;
    *) printf 'unknown scene: %s\n' "$scene" >&2; exit 2 ;;
esac

log() { printf '== %s %s %s\n' "$(date +%T)" "$scene" "$*"; }
# The centre of the last observed text run matching the extended regular
# expression $1, as X,Y.
locate() {
    "$ne" drive observe 2>/dev/null | grep -E -- "$1" | tail -1 |
        sed -E 's/^ *\[t[0-9]+\] +([0-9]+), +([0-9]+) +([0-9]+)x([0-9]+).*/\1 \2 \3 \4/' |
        awk '{printf "%d,%d", $1 + $3 / 2, $2 + $4 / 2}'
}
# Wait up to 30 seconds for text matching $1 to be on screen.
await() {
    for _ in $(seq 15); do
        "$ne" drive observe 2>/dev/null | grep -qE -- "$1" && return 0
        sleep 2
    done
    log "did not appear: $1"
    return 1
}
# Wait up to 60 seconds for text matching $1 to leave the screen.
await_gone() {
    for _ in $(seq 30); do
        "$ne" drive observe 2>/dev/null | grep -qE -- "$1" || return 0
        sleep 2
    done
    log "did not go: $1"
    return 1
}
shot() {
    "$ne" drive hover 1,1 >/dev/null 2>&1
    sleep 1
    "$ne" shot "$1" >/dev/null && log "shot $1" || log "shot failed: $1"
}
release() {
    : >"$config/fixture-release.$1"
}

mkdir -p "$config"
rm -f "$config"/fixture-release.*
cp "$here/plan-card-scene/frames.jsonl" "$config/fixture-frames.jsonl"
printf '%s\n' 'The total now rounds once. The tax export check and the changelog are next.' \
    >"$config/fixture-reply.md"
# The first turn settles a moment after it answers, as later ones do.
printf '1\n' >"$config/fixture-first-turn-seconds"
# A fresh fixture has no project open yet; opening one again is harmless.
"$ne" cli project open "$fixture/project" >/dev/null 2>&1 || log "project open failed"
sleep 2
"$ne" cli --json agent spawn --provider claude --model haiku --surface chat \
    --repository "$fixture/project" --prompt 'Fix the invoice rounding drift.' >/dev/null ||
    log "spawn failed"
# The conversation opens from its channel's row in the sidebar; the replay
# holds while the agent works, so the plan is there by then.
opened=
for _ in $(seq 20); do
    sleep 4
    "$ne" drive hover 1,1 >/dev/null 2>&1
    sleep 1
    row=$(locate 'New channel|invoice|rounding drift')
    [ -n "$row" ] || continue
    "$ne" drive click "$row" >/dev/null 2>&1
    sleep 3
    "$ne" drive observe 2>/dev/null | grep -qE 'of 4|Reproduce the|tools|commands|rounding tests' || continue
    opened=1
    break
done
if [ -z "$opened" ]; then
    "$ne" shot "${scene}-did-not-open" >/dev/null 2>&1
    log "the conversation did not open"
    release working
    release asked
    exit 1
fi

if [ "$scene" = narrow ]; then
    shot narrow-plan-working
    release working
    release asked
    exit 0
fi
shot plan-working
card=$(locate 'Check the tax export')
if [ -n "$card" ]; then
    "$ne" drive hover "$card" >/dev/null 2>&1
    sleep 1
    "$ne" shot plan-hover >/dev/null && log "shot plan-hover" || log "shot failed: plan-hover"
else
    log "the card's pending step was not found"
fi
release working
await 'git push|Push the rounding' && sleep 2
shot plan-waiting
# The reader refuses the push, and the turn answers with steps still left.
"$ne" drive click 'Deny' >/dev/null 2>&1 || log "not found: Deny"
sleep 2
release asked
await 'rounds once|changelog are next'
# The turn has ended once its closing line stops saying it responds.
await_gone 'Responding' && sleep 1
shot plan-finished
# The turn's strip lists its steps when opened: the tests' run, and before
# this change a row for each task the agent added or updated.
strip=$(locate 'used [0-9]+ tools|Ran [0-9]+ commands|Ran cargo test')
if [ -n "$strip" ]; then
    "$ne" drive click "$strip" >/dev/null 2>&1
    sleep 2
fi
shot plan-strip
