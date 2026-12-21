#!/bin/bash
# Three short Claude turns, for native evidence of how a finished exchange
# folds under its "Worked for" line (#6937, #8732): the first fixes a test
# with narration and commands, the second starts a helper in the background
# that is still working when it answers, and the third answers a small
# follow-up. Offline: the synthetic provider replays frames written by
# worked-fold-scene/frames.py.
#
# Run on the build host with CAGENTS_EVIDENCE_TASK naming a native-evidence
# task, inside a ready session:
#
#   scripts/native-evidence start before --width 1200 --height 1100
#   tests/fixtures/worked-fold-scene.sh
#   scripts/native-evidence stop
#
# It shoots, with the side's prefix as native-evidence does:
#
#   worked-helper      all three answered, from the top: the first exchange
#                      folded, and the second, whose helper is still working
#   worked-find        Find on words under the first exchange's fold
#   worked-find-closed the same, once Find is closed again
set -euo pipefail
. "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
require_fixture_home CLAUDE_CONFIG_DIR "$CAGENTS_EVIDENCE_TASK/fixture/home/.claude"

here=$(cd -- "$(dirname -- "$0")" && pwd)
evidence() { "${CAGENTS_EVIDENCE_TOOL:-$here/../../scripts/native-evidence}" "$@"; }
: "${CAGENTS_EVIDENCE_TASK:?name a native-evidence task}"
fixture=$CAGENTS_EVIDENCE_TASK/fixture
config=$fixture/home/.claude
title='Flaky timer'

# Never create a provider directory except inside an existing evidence fixture.
[ -d "$fixture/bin" ] && [ -d "$fixture/home/project/.git" ] && [ -d "$config" ] || {
    printf '%s\n' 'worked-fold-scene: start native-evidence first' >&2
    exit 2
}

shot() {
    evidence drive hover 1,1 >/dev/null
    sleep 1
    evidence shot "worked-$1"
}

wait_recorded() {
    for _ in $(seq "$2"); do
        if rg -q "\"uuid\":\"$1" "$config/projects" 2>/dev/null; then return 0; fi
        sleep 1
    done
    printf 'worked-fold-scene: %s never arrived\n' "$1" >&2
    return 1
}

# Replays TURN's frames for the next message, sent with WORDS (or, for the
# first, the agent spawned with them), and waits for its answer.
turn() {
    /usr/bin/python3 "$here/worked-fold-scene/frames.py" "$1" "$config/fixture-frames.jsonl.next"
    mv "$config/fixture-frames.jsonl.next" "$config/fixture-frames.jsonl"
    if [ -z "${agent:-}" ]; then
        agent=$(evidence cli --json agent spawn --provider claude --model haiku --surface chat \
            --repository "$fixture/home/project" --channel "$channel" --prompt "$2" |
            /usr/bin/python3 -c 'import json,sys; print(json.load(sys.stdin)["data"]["agent"]["id"])')
    else
        evidence cli agent send "$agent" "$2" >/dev/null
    fi
    wait_recorded "worked-$1-answer-" 60
    sleep 2
}

open_channel() {
    local opened=false
    for _ in 1 2 3; do
        evidence drive key ctrl+shift+p >/dev/null
        for words in 'Search commands' 'Open settings'; do
            if evidence drive wait "$words" --timeout 3 >/dev/null 2>&1; then opened=true; fi
        done
        [ "$opened" = true ] && break
        evidence drive key Escape >/dev/null
        sleep 1
    done
    [ "$opened" = true ] || { printf '%s\n' 'worked-fold-scene: command palette did not open' >&2; exit 1; }
    evidence drive type "# $title" >/dev/null
    evidence drive key Return >/dev/null
    sleep 2
}

evidence cli project open "$fixture/home/project" >/dev/null
channel=$(evidence cli --json channel spawn --repository "$fixture/home/project" --title "$title" |
    /usr/bin/python3 -c 'import json,sys; print(json.load(sys.stdin)["data"]["channel"]["id"])')
agent=
turn fix 'The timer test is flaky; fix it.'
open_channel
turn survey 'Check whether other suites have the same race.'
turn changelog 'Thanks. Add it to the changelog.'
rm -f "$config/fixture-frames.jsonl"
evidence drive scroll --at 400,400 v -- -60 >/dev/null
sleep 1
shot helper

# Find words only the first exchange's folded narration holds, then close it
# as a reader who found what they were looking for would.
evidence drive click 'Fixed: the reader now waits' >/dev/null
evidence drive key ctrl+f >/dev/null
sleep 1
evidence drive type 'schedules its timers' >/dev/null
evidence drive key Return >/dev/null
sleep 2
shot find
evidence drive key Escape >/dev/null
sleep 2
shot find-closed
