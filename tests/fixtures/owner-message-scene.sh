#!/bin/bash
# Native evidence of how a follow-up reads in an agent's conversation when the
# session that started the agent sends it with `cagents agent send`, rather
# than the person typing it. Offline: the coordinator is the synthetic Claude
# and the agent it starts is the offline Codex peer; no live provider,
# account or model is contacted.
#
# It is a steps file for a pair started with the offline Codex peer:
#
#   scripts/native-evidence --remote fw16 --task ~/.local/state/cev/NAME \
#       pair --before origin/main --after . --codex tool-rows --width 1200 \
#       --steps tests/fixtures/owner-message-scene.sh
#
# or, inside a ready session started the same way, run directly with SIDE and
# CAGENTS_EVIDENCE_TASK set.
#
# The person starts a Claude coordinator. Its
# first turn runs this side's real `cagents agent spawn` as a Bash call, which
# starts a Codex agent, neon, in the channel "Gate measurement", with a task
# the coordinator wrote. The person
# then asks the coordinator to pass on a review; its turn runs `cagents agent
# send neon --prompt-file`, so neon's next prompt is the coordinator's long
# note. Shots, with the side's prefix:
#
#   owner-message          neon's conversation, the note as it arrived
#   owner-message-open     the same, the note's row opened
#   owner-message-restart  after the session is stopped and started again,
#                          with a fresh daemon, which reads the conversation
#                          back from the Codex peer's history
#
# OWNER_SCENE_RESTART=0 leaves out the restart.
set -euo pipefail
if [ "${CAGENTS_AGENT_AUTHORITY+x}" ]; then
    printf '%s\n' 'owner-message-scene: run on the native-evidence host through plain SSH; inherited agent authority was not modified' >&2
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
    printf '%s\n' 'owner-message-scene: set CAGENTS_EVIDENCE_TASK to the native-evidence task, whose fixture holds the home guard' >&2
    exit 2
}
. "$fixture_guard"
require_fixture_home HOME "${task:+$task/fixture/home}"
require_fixture_home CLAUDE_CONFIG_DIR "$task/fixture/home/.claude"
require_fixture_home CODEX_HOME "$task/fixture/home/.codex"

: "${SIDE:?set SIDE to before or after}"
if ! declare -F evidence >/dev/null; then
    here=$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")
    evidence() { "${CAGENTS_EVIDENCE_TOOL:-$here/../../scripts/native-evidence}" "$@"; }
fi
config=$task/fixture/home/.claude
codex_home=$task/fixture/home/.codex
project=$task/fixture/home/project
[ -d "$config" ] && [ -d "$project/.git" ] || {
    printf '%s\n' 'owner-message-scene: start native-evidence first' >&2
    exit 2
}
[ -d "$codex_home" ] || {
    printf '%s\n' 'owner-message-scene: start native-evidence with --codex tool-rows' >&2
    exit 2
}
# This side's own CLI: the provider's PATH need not hold the development
# build.
cli=$task/target-$SIDE/dev-runtime/cagents
[ -x "$cli" ] || { printf '%s\n' "owner-message-scene: no CLI at $cli" >&2; exit 2; }

log() { printf '== %s %s\n' "$(date +%T)" "$*" >&2; }

visible() {
    evidence drive observe 2>/dev/null | grep -qE -- "$1"
}

# Wait up to $2 seconds for text matching $1; on a timeout keep what the
# window showed, then fail.
await() {
    local pattern=$1 seconds=${2:-60} waited=0
    while ! visible "$pattern"; do
        if [ "$waited" -ge "$seconds" ]; then
            log "not shown within ${seconds}s: $pattern"
            evidence drive observe >&2 || :
            evidence shot "debug-missing" >&2 || :
            exit 1
        fi
        sleep 2
        waited=$((waited + 2))
    done
}

# Wait up to $2 seconds until a session titled $1 is listed idle.
await_idle() {
    local waited=0
    until evidence cli --json sessions --all |
        jq -e --arg title "$1" 'any(.. | objects | select(.title? == $title and .state? != null); .state == "idle")' >/dev/null; do
        if [ "$waited" -ge "$2" ]; then
            log "$1 is not idle within ${2}s"
            evidence cli --json sessions --all >&2 || :
            exit 1
        fi
        sleep 2
        waited=$((waited + 2))
    done
}

# Wait up to $2 seconds until the Codex peer has recorded text $1 in a
# finished turn: a session can read idle before its first turn starts.
await_recorded() {
    local waited=0
    until grep -rqsF -- "$1" "$codex_home/sessions"; do
        if [ "$waited" -ge "$2" ]; then
            log "no turn recorded $1 within ${2}s"
            exit 1
        fi
        sleep 2
        waited=$((waited + 2))
    done
}

shot() {
    evidence drive hover 1,1 >/dev/null
    sleep 1
    evidence shot "$1"
}

# The centre of the sidebar row titled $1, matched on its last word. The
# transcript names the coordinator too ("Message from Coordinate the gate
# study"), so only the sidebar's runs count.
sidebar_row() {
    evidence drive --json observe 2>/dev/null | /usr/bin/python3 -c '
import json, sys
word = sys.argv[1].split()[-1].lower()
runs = [r for r in json.load(sys.stdin)["runs"]
        if r["x"] + r["width"] / 2 < 260 and r["y"] > 90 and word in r["text"].lower()]
if not runs:
    raise SystemExit(1)
r = min(runs, key=lambda r: r["y"])
print("{},{}".format(round(r["x"] + r["width"] / 2), round(r["y"] + r["height"] / 2)))
' "$1"
}

# Show the channel titled $1 by clicking its sidebar row.
show() {
    local waited=0 point
    until point=$(sidebar_row "$1"); do
        if [ "$waited" -ge 30 ]; then
            log "no sidebar row for $1"
            evidence shot debug-sidebar >&2 || :
            exit 1
        fi
        sleep 2
        waited=$((waited + 2))
    done
    evidence drive click "$point" >/dev/null
    sleep 2
}

channel() {
    evidence cli --json channel spawn --repository "$project" --title "$1" |
        jq -er '.data.channel.id'
}

note=$project/review-note.md
answer='Building on the review: I will log Var_s(b) against Var(A) on the running jobs and leave the state-centred and constant-gate arms to their owners.'

if [ "${OWNER_SCENE_RESUMED:-0}" != 1 ]; then
    evidence cli project open "$project" >/dev/null
    sleep 2
    printf '%s\n' 2 >"$config/fixture-first-turn-seconds"
    rm -f "$config/fixture-frames.jsonl" "$config/fixture-run-once"
    first='Measured: the gate opens on 24% of samples, mostly where the critic under-values the state.'
    jq -n --arg answer "$first" \
        '{name: "Gate measurement", items: [], answer: $answer}' >"$codex_home/fixture-turn.json"
    # A restarted conversation reads its every turn back, as from Codex.
    touch "$codex_home/fixture-user-items" "$codex_home/fixture-rollouts" "$codex_home/fixture-thread-history"
    cat >"$note" <<'NOTE'
Update from the review of the gate in the delight runs. Findings:

- No implementation bugs. The straight-through estimator gives the expected gradient on unclipped samples and zero on clipped ones, the gate's inputs are detached, and the sign and units are right.
- The main conceptual issue: with one-step targets, the advantage is a per-state offset plus the action's own effect. The offset is mostly critic error, so the gate amplifies states the critic under-values. It tracks critic error, not action quality.
- Implication: centre the gate's input on the state and scale it by the spread within the state, for example Q(s,a) minus the mean of Q(s,a') over sampled actions.
- A constant-gate ablation is already running. It tests whether the gate's gain over the control is selectivity or only step size.

Please build on this: don't re-derive it, and avoid duplicating the state-centred and constant-gate arms.
NOTE

    measurement=$(channel 'Gate measurement')
    printf 'Started neon to measure the gate.\n' >"$config/fixture-reply.md"
    printf '%q agent spawn --provider codex --surface chat --name neon --project %q --channel %q %q\n' \
        "$cli" "$project" "$measurement" 'Measure how often the delight gate opens, and where.' \
        >"$config/fixture-run-once"
    log 'the coordinator starts neon'
    evidence cli agent spawn --provider claude --surface chat --name coordinator \
        --project "$project" 'Coordinate the gate study.' >/dev/null
    await_idle 'Gate measurement' 120
    await_recorded "$first" 120

    log 'the coordinator passes on the review'
    jq -n --arg answer "$answer" '{name: "Gate measurement", items: [], answer: $answer}' \
        >"$codex_home/fixture-turn.json"
    printf 'Sent the review to neon.\n' >"$config/fixture-reply.md"
    printf '%q agent send neon --prompt-file %q\n' "$cli" "$note" >"$config/fixture-run-once"
    evidence cli agent send coordinator 'Pass the gate review on to neon.' >/dev/null
fi

show 'Gate measurement'
await 'leave the state|state-centred and constant|Building on' 120
sleep 3
if [ "${OWNER_SCENE_RESUMED:-0}" = 1 ]; then
    shot owner-message-restart
    exit 0
fi
shot owner-message
# Opens the note's row where it is one; the person's own bubble has nothing
# to open, and the shot shows it as it is. The agent's first task, which the
# coordinator wrote too, is a row of its own above it where it is one.
if visible 'Message from.*Update from the review'; then
    evidence drive click 'Update from the review' >/dev/null
    await 'avoid duplicating' 20
fi
shot owner-message-open

if [ "${OWNER_SCENE_RESTART:-1}" = 1 ]; then
    log 'restart'
    evidence stop >/dev/null
    evidence start "$SIDE" --keep-state --codex tool-rows --width 1200 9>&-
    OWNER_SCENE_RESUMED=1 SIDE=$SIDE CAGENTS_EVIDENCE_TASK=$task bash "${BASH_SOURCE[0]}"
fi
