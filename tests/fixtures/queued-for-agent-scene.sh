#!/bin/bash
# Native evidence of what others queued for an agent, in the queue above its
# composer. Offline: both agents are the synthetic Claude; no live provider,
# account or model is contacted.
#
# It is a steps file for a pair:
#
#   scripts/native-evidence --remote fw16 --task ~/.local/state/cev/NAME \
#       pair --before origin/main --after . --width 1200 \
#       --steps tests/fixtures/queued-for-agent-scene.sh
#
# or, inside a ready session started with --width 1200, run directly with SIDE
# and CAGENTS_EVIDENCE_TASK set.
#
# "Lead" starts the agent builder in the channel "Release build". While
# builder is held in its first turn, Lead gives it more work with
# `cagents agent send`. Shots of builder's chat, with the side's prefix:
#
#   queued-one    one prompt of Lead's waits
#   queued-three  two of Lead's, and a message of the person's own
#   queued-stop   the person presses Stop, which Claude answers 15 seconds
#                 later: their own message is back in the composer
#   queued-after  the turn has stopped, and what Lead queued went on
set -euo pipefail
if [ "${CAGENTS_AGENT_AUTHORITY+x}" ]; then
    printf '%s\n' 'queued-for-agent-scene: run on the native-evidence host through plain SSH; inherited agent authority was not modified' >&2
    exit 77
fi
task=${CAGENTS_EVIDENCE_TASK:-${task:-}}
# A pair runs this file from the task's directory, beside the guard the
# fixture installs rather than the checkout's.
fixture_guard=$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh
if [ ! -f "$fixture_guard" ] && [ -n "$task" ]; then
    fixture_guard=$task/fixture/bin/lib/fixture-home.sh
fi
[ -f "$fixture_guard" ] || {
    printf '%s\n' 'queued-for-agent-scene: set CAGENTS_EVIDENCE_TASK to the native-evidence task, whose fixture holds the home guard' >&2
    exit 2
}
. "$fixture_guard"
require_fixture_home HOME "${task:+$task/fixture/home}"
require_fixture_home CLAUDE_CONFIG_DIR "$task/fixture/home/.claude"

: "${SIDE:?set SIDE to before or after}"
if ! declare -F evidence >/dev/null; then
    here=$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")
    evidence() { "${CAGENTS_EVIDENCE_TOOL:-$here/../../scripts/native-evidence}" "$@"; }
fi
config=$task/fixture/home/.claude
project=$task/fixture/home/project
[ -d "$config" ] && [ -d "$project/.git" ] || {
    printf '%s\n' 'queued-for-agent-scene: start native-evidence first' >&2
    exit 2
}
# This side's own CLI: the provider's PATH need not hold the development
# build.
cli=$task/target-$SIDE/dev-runtime/cagents
[ -x "$cli" ] || { printf '%s\n' "queued-for-agent-scene: no CLI at $cli" >&2; exit 2; }

# The composer, at the session's width of 1200.
composer=${QUEUED_SCENE_COMPOSER:-536,814}
ran=$config/fixture-lead-ran

shot() {
    evidence drive hover 1,1 >/dev/null
    sleep 1
    evidence shot "$1"
}

# Has Lead run $2 in a turn prompted with $1. Its provider takes the command
# once, and leaves $ran when it succeeded.
lead_runs() {
    local waited=0
    rm -f "$ran"
    printf '%s && touch %q\n' "$2" "$ran" >"$config/fixture-run-once"
    if [ "$1" = start ]; then
        evidence cli agent spawn --provider claude --surface chat --name lead \
            --project "$project" --channel "$(channel Lead)" 'Lead the release.' >/dev/null
    else
        evidence cli agent send lead "$1" >/dev/null
    fi
    until [ -e "$ran" ]; do
        if [ "$waited" -ge 60 ]; then
            printf '%s\n' "queued-for-agent-scene: Lead did not run: $2" >&2
            evidence shot debug-lead >&2 || :
            exit 1
        fi
        sleep 1
        waited=$((waited + 1))
    done
    sleep 2
}

channel() {
    evidence cli --json channel spawn --repository "$project" --title "$1" |
        jq -er '.data.channel.id'
}

evidence cli project open "$project" >/dev/null
sleep 2
rm -f "$config/fixture-frames.jsonl" "$config/fixture-turn-seconds"
# Lead's first turn ends by itself. The file is gone before builder starts, so
# builder's lasts until it is stopped.
seconds=$config/fixture-first-turn-seconds
printf '1\n' >"$seconds"
trap 'rm -f "$config/fixture-run-once" "$config/fixture-stop-answer-seconds" "$ran" "$seconds"' EXIT

build=$(channel 'Release build')
lead_runs start "$(printf 'rm -f %q && %q agent spawn --provider claude --surface chat --name builder --project %q --channel %q %q' \
    "$seconds" "$cli" "$project" "$build" 'Build the release on every platform.')"
evidence drive click 'Release build' >/dev/null
sleep 4

lead_runs 'Have builder check the signatures next.' \
    "$(printf '%q agent send builder %q' "$cli" 'Check the signatures of the packages you built.')"
shot queued-one

lead_runs 'Then the changelog.' \
    "$(printf '%q agent send builder %q' "$cli" 'Compare the changelog with what was merged since the last release, and list what it misses.')"
evidence drive click "$composer" >/dev/null
evidence drive type 'Skip the 32-bit build.' >/dev/null
evidence drive key ctrl+shift+Return >/dev/null
sleep 3
shot queued-three

printf '15\n' >"$config/fixture-stop-answer-seconds"
# The Stop control, or Escape in the composer where it cannot be read.
if ! evidence drive click 'Cancel active turn' >/dev/null 2>&1; then
    evidence drive click "$composer" >/dev/null
    evidence drive key Escape >/dev/null
fi
sleep 2
shot queued-stop
sleep 20
shot queued-after
