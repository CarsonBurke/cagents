#!/bin/bash
# Native evidence for a channel deleted while its automation's run waits for
# usage or for a sign-in, using only the offline Codex `tool-rows` peer.
#
# Start with --codex tool-rows. A pair steps file can run
#   CAGENTS_EVIDENCE_TASK=$task "$tool/tests/fixtures/automation-channel-scene.sh"
#
# For each of the two, one run is stopped in its first turn, and one waits
# before it starts, in the channel an earlier run left. Each channel is deleted
# meanwhile, then the account comes back. Every run must go on in a new channel
# that shows its chat, and finish, without sending the automation's prompt twice. Shoots, for each:
#
#   CAUSE-waits    the stopped run, while it waits.
#   CAUSE-deleted  the same, once its channel is gone.
#   CAUSE-went-on  the same, after the account came back.
set -euo pipefail
here=$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")
. "$here/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"
ne=${CAGENTS_EVIDENCE_COMMAND:-$here/../../scripts/native-evidence}
fixture=$CAGENTS_EVIDENCE_TASK/fixture
project=$fixture/home/project
home=$fixture/home/.codex
require_fixture_home CODEX_HOME "$home"
notes=$CAGENTS_EVIDENCE_TASK/scene-${SIDE:-side}-automation-channel
require_fixture_home CAGENTS_EVIDENCE_NOTES "$notes"
mkdir -p "$notes"
failed=0

fail() {
    echo "FAILED: $1" >&2
    failed=1
}
usage() { # weekly % used: what the provider answers from now on
    "$ne" env sh -c 'now=$(date +%s); allowed=true
        [ "$1" -lt 100 ] || allowed=false
        printf "{\"ordinaryUsageAllowed\":$allowed,\"rateLimits\":{\"limitId\":\"codex\",\"planType\":\"plus\",\"primary\":{\"usedPercent\":5,\"windowDurationMins\":300,\"resetsAt\":%s},\"secondary\":{\"usedPercent\":%s,\"windowDurationMins\":10080,\"resetsAt\":%s}}}\n" \
            "$((now + 4 * 3600))" "$1" "$((now + 2 * 86400))" >"$HOME/.codex/fixture-rate-limits.json"' sh "$1"
}
refresh() {
    "$ne" cli account info --account codex/system --refresh >"$notes/refresh.txt" 2>&1 || :
}
stop_account() { # cause
    case $1 in
        usage) usage 100 ;;
        sign-in) "$ne" env sh -c 'touch "$HOME/.codex/fixture-signed-out"' ;;
    esac
}
restore_account() {
    "$ne" env sh -c 'rm -f "$HOME/.codex/fixture-signed-out"'
    usage 20
}
create() { # name, prompt: saves an automation, and prints it
    jq -n --arg name "$1" --arg prompt "$2" --arg project "$project" '{
        name: $name,
        prompt: $prompt,
        agent: {
            provider: "Codex",
            account: "codex/system",
            target: {repository: $project, directory: $project, channel: null},
            surface: "Chat",
            model: null,
            permission_mode: null,
            reasoning_effort: null
        },
        schedule: {pattern: {daily: {hour: 9, minute: 0}}, timezone: "UTC"},
        session_mode: "fresh",
        visibility: "headfull",
        precheck: null
    }' >"$notes/definition.json"
    "$ne" cli --json automation create --definition "$notes/definition.json" | jq -c .data.automation
}
run() { # automation
    "$ne" cli automation run-now "$(jq -r .id <<<"$1")" \
        --execution-revision "$(jq -r .execution_revision <<<"$1")" \
        --request-id "$(cat /proc/sys/kernel/random/uuid)" --confirm >"$notes/run-now.txt" 2>&1 ||
        fail "run-now: $(cat "$notes/run-now.txt")"
}
latest() { # automation: its newest run
    "$ne" cli --json automation history | jq -c --arg id "$(jq -r .id <<<"$1")" \
        '[.data | .. | objects | select(.automation? == $id and .created_ms?)] | max_by(.created_ms)'
}
reaches() { # automation, jq condition on its newest run, seconds
    local run= until=$((SECONDS + $3))
    while [ "$SECONDS" -lt "$until" ]; do
        run=$(latest "$1")
        if jq -e "$2" <<<"$run" >/dev/null 2>&1; then
            return
        fi
        sleep 1
    done
    fail "$(jq -r .definition.name <<<"$1") never reached: $2; it is: $run"
}
channel_of() { # automation: the channel its agent is in now
    "$ne" cli --json automation show "$(jq -r .id <<<"$1")" |
        jq -r '[.data | .. | objects | .channel? // empty | strings] | first // empty'
}
shot() {
    "$ne" drive hover 1,1 >/dev/null
    sleep 1
    "$ne" shot "automation-channel-$1"
    "$ne" drive observe >"$notes/$1.txt" 2>&1 || :
}

"$ne" env sh -c 'set -e; mkdir -p "$HOME/.codex"; chmod 700 "$HOME/.codex"
    touch "$HOME/.codex/fixture-rollouts" "$HOME/.codex/fixture-enforce-usage"
    echo 3 >"$HOME/.codex/fixture-turn-pause"
    echo first@invalid >"$HOME/.codex/fixture-account-email"
    printf "%s\n" "{\"name\": \"Notes\", \"items\": [], \"answer\": \"The notes are ready.\"}" >"$HOME/.codex/fixture-turn.json"'
"$ne" cli project open "$project" >/dev/null
"$ne" drive click Automations >/dev/null

for cause in usage sign-in; do
    restore_account
    refresh
    stopped=$(create "Stopped for $cause" "Write the $cause notes while running.")
    unstarted=$(create "Unstarted for $cause" "Write the $cause notes from the start.")
    run "$unstarted"
    reaches "$unstarted" '.state == "succeeded"' 60

    # The daemon still takes the account to be fine, so the run starts.
    stop_account "$cause"
    run "$stopped"
    reaches "$stopped" '.run != null and .state == "accepted" and ((.diagnostic // "") | startswith("Waiting for"))' 60
    refresh
    run "$unstarted"
    reaches "$unstarted" '.run == null and .state == "accepted" and ((.diagnostic // "") | startswith("Waiting for"))' 30
    latest "$stopped" >&2
    latest "$unstarted" >&2

    "$ne" drive wait "Stopped for $cause" --timeout 30 >/dev/null
    "$ne" drive click "Select automation Stopped for $cause" >/dev/null
    sleep 3
    "$ne" drive click ' · Manual · ' >/dev/null
    sleep 3
    shot "$cause-waits"

    for automation in "$stopped" "$unstarted"; do
        name=$(jq -r .definition.name <<<"$automation")
        channel=$(channel_of "$automation")
        echo "$name: channel ${channel:-none}" >&2
        [ -n "$channel" ] || { fail "$name has no channel"; continue; }
        "$ne" cli channel close "$channel" >"$notes/close.txt" 2>&1 || fail "$name: $(cat "$notes/close.txt")"
    done
    sleep 3
    "$ne" cli channel list >&2 || :
    latest "$stopped" >&2
    latest "$unstarted" >&2
    shot "$cause-deleted"

    restore_account
    refresh
    reaches "$stopped" '.state == "succeeded"' 150
    reaches "$unstarted" '.state == "succeeded"' 60
    "$ne" cli channel list >&2 || :
    latest "$stopped" >&2
    latest "$unstarted" >&2
    shot "$cause-went-on"
    # Its chat is in the channel it went on in.
    for name in "Stopped for $cause" "Unstarted for $cause"; do
        grep -q "Open channel $name, 1 chat," "$notes/$cause-went-on.txt" ||
            fail "$name: its new channel doesn't show its chat"
    done
    "$ne" drive click "Back to Stopped for $cause" >/dev/null || :
    sleep 1
    "$ne" drive click 'Back to the automation list' >/dev/null || :
    sleep 1
    for said in "Write the $cause notes while running." "Write the $cause notes from the start."; do
        echo "sent: $said $("$ne" env sh -c 'grep -rlF -- "$1" "$HOME/.codex/sessions" 2>/dev/null | wc -l' sh "$said") conversations," \
            "$("$ne" env sh -c 'grep -rhF -- "$1" "$HOME/.codex/sessions" 2>/dev/null | grep -c "\"user_message\"\|\"UserMessage\"\|\"role\": *\"user\""' sh "$said" || :) messages" >&2
    done
done
# The app keeps them there when it opens again.
"$ne" relaunch &
"$ne" drive wait Projects --timeout 60 >/dev/null
sleep 5
"$ne" drive observe >"$notes/relaunched.txt" 2>&1 || :
for cause in usage sign-in; do
    grep -q "Open channel Stopped for $cause, 1 chat," "$notes/relaunched.txt" ||
        fail "Stopped for $cause: its channel doesn't show its chat once the app opens again"
done
exit "$failed"
