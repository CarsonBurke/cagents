#!/bin/bash
# Native evidence of where an agent's request for scheduled work shows. Run
# inside a native-evidence session; no live provider, account or model is
# contacted.
#
#   scripts/native-evidence start after
#   CAGENTS_EVIDENCE_TASK=... SIDE=after tests/fixtures/automation-request-scene.sh
#   scripts/native-evidence stop
#
# From a cagents session, give `scripts/native-evidence --remote fw16 pair`
# a steps file that runs `CAGENTS_EVIDENCE_TASK=$task
# "$tool/tests/fixtures/automation-request-scene.sh"`, with SIDE set as the
# pair sets it.
#
# In the channel "Release lead", the synthetic Claude runs this side's real
# `cagents automation propose` as a Bash call, asking to schedule a daily
# review of the project. Shoots:
#
#   request   the window once the request is pending, the channel shown.
#   elsewhere the same, with another channel shown, so the request is found
#             from the sidebar.
#   review    the review dialog the request's Review request opens.
#
# The channel is then deleted while its request still waits:
#
#   closed    the request's own project, another channel shown.
#   closed-elsewhere  another project shown.
#   closed-review     the review, opened from there by the request's row in the
#             sidebar. Skipped where the sidebar has no such row.
set -euo pipefail

here=$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")
. "$here/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
evidence() { "${CAGENTS_EVIDENCE_TOOL:-$here/../../scripts/native-evidence}" "$@"; }
. "$here/lib/palette.sh"
: "${CAGENTS_EVIDENCE_TASK:?name a ready native-evidence task}"
: "${SIDE:?set SIDE to before or after}"
fixture=$CAGENTS_EVIDENCE_TASK/fixture
config=$fixture/home/.claude
definition=$fixture/automation-request.json
require_fixture_home CLAUDE_CONFIG_DIR "$config"
require_fixture_home CLAUDE_CONFIG_DIR "$config/fixture-run-once"
require_fixture_home CLAUDE_CONFIG_DIR "$config/fixture-reply.md"
require_fixture_home HOME "$definition"
[ -d "$fixture/home/project/.git" ] && [ -d "$config" ] || {
    printf '%s\n' 'automation-request-scene: start native-evidence first' >&2
    exit 2
}
# This side's own CLI: the provider's PATH need not hold the development
# build.
cli=$CAGENTS_EVIDENCE_TASK/target-$SIDE/dev-runtime/cagents
[ -x "$cli" ] || { printf '%s\n' "automation-request-scene: no CLI at $cli" >&2; exit 2; }

log() { printf '== %s %s\n' "$(date +%T)" "$*" >&2; }

shot() {
    evidence drive hover 1,1 >/dev/null
    sleep 1
    evidence shot "$1"
}

visible() {
    evidence drive observe 2>/dev/null | grep -qE -- "$1"
}

# Wait up to $2 seconds for text matching $1. On a timeout the scene keeps
# what the window showed, then fails.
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

channel() {
    evidence cli --json channel spawn --repository "$fixture/home/project" --title "$1" |
        jq -er '.data.channel.id'
}

# The centre of the sidebar row titled $1, matched on its last word.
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

# Show the channel titled $1, by its sidebar row or else the command palette.
show() {
    local tries=0 point
    until point=$(sidebar_row "$1"); do
        # A project can start folded, which hides its channels.
        if visible 'Expand project project'; then
            evidence drive click 'Expand project project' >/dev/null || :
        fi
        tries=$((tries + 1))
        [ "$tries" -lt 10 ] || break
        sleep 2
    done
    if [ "$tries" -lt 10 ]; then
        evidence drive click "$point" >/dev/null
    else
        palette "# $1"
    fi
    sleep 2
}

evidence cli project open "$fixture/home/project" >/dev/null
trap 'rm -f "$config/fixture-run-once" "$config/fixture-reply.md"' EXIT

jq -n --arg project "$fixture/home/project" '{
    name: "Daily risk review",
    prompt: "Review the day'"'"'s changes and summarize risks.",
    agent: {
        provider: "Claude",
        account: null,
        target: {repository: $project, directory: $project, channel: null},
        surface: "Chat",
        model: null,
        permission_mode: null,
        reasoning_effort: null
    },
    schedule: {pattern: {daily: {hour: 9, minute: 0}}, timezone: "America/Vancouver"},
    session_mode: "fresh",
    precheck: null
}' >"$definition"
printf '%s\n' 'I asked you to approve a daily risk review.' >"$config/fixture-reply.md"
printf '%q automation propose --request-id %q --definition %q\n' \
    "$cli" "$(cat /proc/sys/kernel/random/uuid)" "$definition" >"$config/fixture-run-once"

# A second channel to show while the request waits in the first.
channel 'Notes' >/dev/null
id=$(channel 'Release lead')
evidence cli --json agent spawn --provider claude --surface chat --name release-lead \
    --repository "$fixture/home/project" --channel "$id" \
    --prompt 'Schedule a daily risk review of this project.' >/dev/null
show 'Release lead'
await 'approve a daily|daily risk review\.' 90
# The request is read once the daemon says it changed.
await 'Review request|Review' 30
sleep 2
log request
shot request

log elsewhere
show 'Notes'
sleep 2
shot elsewhere

log review
show 'Release lead'
evidence drive click 'Review request' >/dev/null
await 'Approve and turn on|Approve bot|Approve scheduled work' 60
shot review
evidence drive key Escape >/dev/null

# The conversation closes before anyone answered it.
second=$fixture/home/second
require_fixture_home HOME "$second"
git init -q -b main "$second"
git -C "$second" -c user.name=Fixture -c user.email=fixture@example.invalid \
    commit -q --allow-empty -m 'Start the project'
evidence cli channel close "$id" --yes >/dev/null
show 'Notes'
# The row and the notice both come from one read of the pending requests.
await "isn't open here" 60
log closed
shot closed

evidence cli project open "$second" >/dev/null
elsewhere=$(evidence cli --json channel spawn --repository "$second" --title 'Elsewhere' |
    jq -er '.data.channel.id')
[ -n "$elsewhere" ]
sleep 2
show 'Elsewhere'
log closed-elsewhere
shot closed-elsewhere

if point=$(sidebar_row 'Daily risk review'); then
    log closed-review
    evidence drive click "$point" >/dev/null
    await 'Approve and turn on|Approve bot|Approve scheduled work' 60
    shot closed-review
    evidence drive key Escape >/dev/null
fi
