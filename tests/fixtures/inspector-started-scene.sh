#!/bin/bash
# A Claude conversation that started two agents of its own through cagents,
# one still working and one that finished its pull requests, in a channel with
# two automations, one enabled and one paused: native evidence of the
# inspector's Work, Agents and Scheduled sections listing what a conversation
# set going through cagents beside its own work, its provider's own subagents
# and its schedule.
#
# Run from a checkout on the build host, with CAGENTS_EVIDENCE_TASK naming a
# scripts/native-evidence task (see "Native evidence" in docs/development.md),
# inside a ready session:
#
#   scripts/native-evidence start after --width 1200
#   tests/fixtures/inspector-started-scene.sh
#   scripts/native-evidence stop
#
# From a cagents session, give `scripts/native-evidence --remote fw16 pair` a
# steps file that runs it as `CAGENTS_EVIDENCE_TASK=$task
# "$tool/tests/fixtures/inspector-started-scene.sh"`.
#
# The conversation's fixture Claude runs `cagents agent spawn` for it, as a
# conversation does, so the agents are its own. The first does the work
# tests/fixtures/conversation-work.py describes, of which the conversation
# does none; the reviewer's first turn lasts five minutes, so it is still
# working when the shots are taken. Shots:
#
#   started-inspector  the conversation with its inspector open
#   started-card       what its link to the first agent's pull request says
#   started-opened     what pressing the working agent's row brings forward
#   automation-opened  what pressing a related automation's row opens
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
# expression $1, or of the leftmost with `first`, as X,Y: an accessible name
# ([aN]) or a run of text read from the screen ([tN]).
locate() {
    "$ne" drive observe 2>/dev/null |
        sed -nE 's/^ *\[[at][0-9]+\] +([0-9]+), +([0-9]+) +([0-9]+)x([0-9]+) +(.*)$/\1 \2 \3 \4 \5/p' |
        grep -E -- "$1" |
        if [ "${2:-}" = first ]; then sort -k1,1n | head -1; else tail -1; fi |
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

mkdir -p "$config"
definition=$(mktemp -p "$CAGENTS_EVIDENCE_TASK" automation.XXXXXX.json)
trap 'rm -f -- "$definition" "$config/fixture-run-once"' EXIT
printf '%s\n' "On it." >"$config/fixture-reply.md"
printf '%s\n' 1 >"$config/fixture-first-turn-seconds"
rm -f "$config/fixture-run-once"
"$ne" env python3 "$here/conversation-work.py" --prompt 'finish the retry budget' --merged 12 \
    >/dev/null || { log "the agent's work could not be prepared"; exit 1; }

"$ne" cli project open "$fixture/home/project" >/dev/null 2>&1 || log "project open failed"
sleep 2
channel=$("$ne" cli --json channel spawn --repository "$fixture/home/project" \
    --title 'Release prep' | jq -er '.data.channel.id') || { log "channel spawn failed"; exit 1; }
lead=$("$ne" cli --json agent spawn --provider claude --model haiku --surface chat \
    --repository "$fixture/home/project" --channel "$channel" --name lead \
    --prompt 'Prepare the 2.4 release.' | jq -er '.data.agent.id') ||
    { log "lead spawn failed"; exit 1; }
sleep 5

# The conversation starts its agents itself, one a turn.
start_agent() {
    printf '%s\n' "$1" >"$config/fixture-first-turn-seconds"
    printf '%s\n' "cagents agent spawn --name $2 --model haiku --surface chat '$3'" \
        >"$config/fixture-run-once"
    "$ne" cli agent send "$lead" "Start an agent to $4." >/dev/null 2>&1 ||
        log "could not ask for $2"
    sleep 12
}
start_agent 1 cache 'Key the response cache by locale and finish the retry budget' \
    'fix the cache and the retries'
start_agent 300 reviewer 'Review the 2.4 release notes' 'review the release notes'
printf '%s\n' 1 >"$config/fixture-first-turn-seconds"
printf '%s\n' 'The cache fix is up as #41, and the release notes are being reviewed.' \
    >"$config/fixture-reply.md"
"$ne" cli agent send "$lead" 'Where are we?' >/dev/null 2>&1 || log "could not ask the lead"

# Two automations start in the conversation's channel: one runs nightly, the
# other was saved paused.
automation() {
    jq -n --arg project "$fixture/home/project" --arg channel "$channel" --arg name "$1" \
        --argjson schedule "$2" '{
        name: $name,
        prompt: "Triage what changed since the last run.",
        agent: {
            provider: "Claude",
            account: null,
            target: {repository: $project, directory: $project, channel: $channel},
            surface: "Chat",
            model: null,
            permission_mode: null,
            reasoning_effort: null
        },
        schedule: $schedule,
        session_mode: "fresh",
        precheck: null
    }' >"$definition"
    "$ne" cli --json automation create --definition "$definition" 2>/dev/null
}
created=$(automation 'Nightly release triage' \
    '{"pattern": {"daily": {"hour": 2, "minute": 0}}, "timezone": "UTC"}') || log "nightly create failed"
# The saved automation is the reply's object with both an ID and a revision.
read -r id revision < <(printf '%s' "$created" | jq -r 'first(.. | objects |
    select(has("id") and has("revision")) | "\(.id) \(.revision)") // empty' 2>/dev/null)
if [ -n "$id" ] && [ -n "$revision" ]; then
    "$ne" cli automation enable "$id" --revision "$revision" --confirm >/dev/null 2>&1 ||
        log "enable failed"
else
    log "no automation ID in: $created"
fi
automation 'Weekly dependency audit' \
    '{"pattern": {"weekly": {"weekday": 1, "hour": 9, "minute": 0}}, "timezone": "UTC"}' \
    >/dev/null || log "weekly create failed"

# The conversation's pane, with its inspector open.
inspect_lead() {
    press 'Open channel Release prep' || true
    sleep 2
    if ! "$ne" drive observe 2>/dev/null | grep -q 'Source control'; then
        "$ne" drive key alt+i >/dev/null 2>&1
        sleep 2
    fi
}
inspect_lead
wait_for 'Review the 2.4' 10
wait_for 'The cache fix' 10
# Before a conversation listed its agents' work, there was none to wait for.
[ "${SIDE:-}" = before ] || wait_for 'merged pull requests, folded' 60
sleep 3
"$ne" drive observe 2>/dev/null |
    grep -E '#41|Work|Merged|Agents|Scheduled|reviewer|cache|Nightly|Weekly' | head -30
shot started-inspector

# The open inspector covers the chat, so the link in its answer is hovered with
# it closed. An agent's pane beside it can link to the same number.
"$ne" drive key alt+i >/dev/null 2>&1
sleep 2
link=$(locate '^([0-9]+ ){4}[^[:alpha:]]*#41' first)
if [ -n "$link" ]; then
    "$ne" drive hover "$link" >/dev/null 2>&1
    sleep 2
    "$ne" shot started-card >/dev/null || log "shot failed: started-card"
else
    log "the answer has no link to #41"
fi
"$ne" drive key alt+i >/dev/null 2>&1
sleep 2

if [ "${SIDE:-}" != before ]; then
    # A related automation's row opens it under Bots.
    press 'Nightly release triage, bot.*opens under Bots'
    sleep 3
    shot automation-opened

    # Its working agent's row brings that agent's pane forward.
    # Back to the lead conversation's pane, the one before Bots,
    # whose inspector is still open.
    for _ in 1 2 3; do
        "$ne" drive key alt+q >/dev/null 2>&1
        sleep 2
        "$ne" drive observe 2>/dev/null | grep -qE 'reviewer · .*opens its pane' && break
    done
    press 'reviewer · .*opens its pane'
    sleep 3
    shot started-opened
fi
