#!/bin/bash
# A Claude conversation whose background reviewer pauses on a check watcher
# of its own, after which the watcher ends and Claude Code never resumes the
# reviewer, for native evidence of what the sidebar row, the tab and the
# inspector say once nothing is left running.
#
# Run from a checkout on the build host, with CAGENTS_EVIDENCE_TASK naming a
# scripts/native-evidence task (see "Native evidence" in docs/development.md),
# inside a ready session:
#
#   scripts/native-evidence start before --width 1500
#   tests/fixtures/stranded-agent-scene.sh
#   scripts/native-evidence stop
#
# A synthetic Claude agent (tests/fixtures/chat-composer-claude.sh) replays
# stranded-agent-scene/turn.jsonl, in frame shapes recorded from Claude Code
# 2.1.325: the lead starts a background reviewer, which starts a background
# watcher of the PR checks and completes while it runs, so it is waiting on
# that work. The lead's turn ends. Three seconds later Claude Code's
# background level is empty: the watcher has gone and the reviewer will not
# report again.
#
# Shots: stranded-waiting as soon as the conversation is open, and
# stranded-settled a little over two minutes after the level emptied, each with
# the side's prefix as native-evidence adds it.
set -u
. "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
require_fixture_home CLAUDE_CONFIG_DIR "$CAGENTS_EVIDENCE_TASK/fixture/home/.claude"

here=$(cd "$(dirname "$0")" && pwd)
ne=$here/../../scripts/native-evidence
: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"
fixture=$CAGENTS_EVIDENCE_TASK/fixture
config=$fixture/home/.claude

log() { printf '== %s %s\n' "$(date +%T)" "$*"; }
shot() {
    "$ne" drive hover 1,1 >/dev/null 2>&1
    sleep 1
    "$ne" shot "$1" >/dev/null && log "shot $1" || log "shot failed: $1"
}

mkdir -p "$config"
cp "$here/stranded-agent-scene/turn.jsonl" "$config/fixture-frames.jsonl"
: >"$config/fixture-reply.md"
"$ne" cli project open "$fixture/home/project" >/dev/null || log "project open failed"
spawned=$("$ne" cli --json agent spawn --provider claude --model haiku --surface chat \
    --repository "$fixture/home/project" --prompt 'Review the translation PRs.' 2>&1) ||
    log "spawn failed: $spawned"
# Open the conversation from its channel's row once its turn has said the
# reviewer is waiting. A busy build host can take a few minutes to start it.
opened=
for _ in $(seq 50); do
    sleep 4
    "$ne" drive hover 1,1 >/dev/null 2>&1
    sleep 1
    # The row is named in the accessibility tree ([aN]) or read from the
    # screen ([tN]).
    row=$("$ne" drive observe 2>/dev/null | grep -F 'Review the translation' |
        grep -v 'Delete channel' | head -1 |
        sed -E 's/^ *\[[at][0-9]+\] +([0-9]+), +([0-9]+) +([0-9]+)x([0-9]+).*/\1 \2 \3 \4/' |
        awk '{printf "%d,%d", $1 + $3 / 2, $2 + $4 / 2}')
    [ -n "$row" ] || continue
    "$ne" drive click "$row" >/dev/null 2>&1
    sleep 3
    # The screen is read by OCR, which splits and misreads words.
    if "$ne" drive observe 2>/dev/null | grep -qiE 'waiting on the'; then
        opened=1
        break
    fi
done
if [ -z "$opened" ]; then
    log "the conversation did not open; spawn said: $spawned"
    "$ne" cli sessions --all 2>&1 | sed 's/^/   /'
    log "the screen read:"
    "$ne" drive observe 2>&1 | sed 's/^/   /'
    exit 1
fi
started=$(date +%s)
shot stranded-waiting
# The level empties three seconds after the turn ends, which was just seen.
# Wait out two minutes' grace from then, with room to spare.
remaining=$((started + 140 - $(date +%s)))
[ "$remaining" -le 0 ] || sleep "$remaining"
shot stranded-settled
log done
