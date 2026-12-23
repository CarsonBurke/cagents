#!/bin/bash
# Native evidence for which account an automation's runs use, and what a run
# says while its account is out of usage, using only the offline Codex
# `tool-rows` peer and two fixture account homes.
#
# Start with --codex tool-rows. A pair steps file can run
#   CAGENTS_EVIDENCE_TASK=$task "$tool/tests/fixtures/automation-account-scene.sh"
#
# The provider's default account has no allowance left; a second one has room.
# "Daily risk review" names no account, and "Release notes" names the default.
# Each is run once. Shoots:
#
#   list    the automations, with what each last did.
#   named   "Release notes" and its run.
#   auto    "Daily risk review" and its run.
#   edit    the editor of "Daily risk review", at its account.
set -euo pipefail
here=$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")
. "$here/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"
ne=${CAGENTS_EVIDENCE_COMMAND:-$here/../../scripts/native-evidence}
fixture=$CAGENTS_EVIDENCE_TASK/fixture
project=$fixture/home/project
alternate=alt-codex
require_fixture_home CODEX_HOME "$fixture/home/.codex"
require_fixture_home CODEX_HOME "$fixture/home/$alternate"
notes=$CAGENTS_EVIDENCE_TASK/scene-${SIDE:-side}-automation-account
require_fixture_home CAGENTS_EVIDENCE_NOTES "$notes"
mkdir -p "$notes"

limits() { # HOME-relative Codex home, weekly % used, days to its reset
    "$ne" env sh -c 'now=$(date +%s)
        allowed=true
        [ "$2" -lt 100 ] || allowed=false
        printf "{\"ordinaryUsageAllowed\":$allowed,\"rateLimits\":{\"limitId\":\"codex\",\"planType\":\"plus\",\"primary\":{\"usedPercent\":5,\"windowDurationMins\":300,\"resetsAt\":%s},\"secondary\":{\"usedPercent\":%s,\"windowDurationMins\":10080,\"resetsAt\":%s}}}\n" \
            "$((now + 4 * 3600))" "$2" "$((now + $3 * 86400))" >"$HOME/$1/fixture-rate-limits.json"' sh "$1" "$2" "$3"
}
shot() {
    "$ne" drive hover 1,1 >/dev/null
    sleep 1
    "$ne" shot "automation-account-$1"
    echo "== $1" >&2
    "$ne" drive observe >"$notes/$1.txt" 2>&1 || :
}
automation() { # name, account ID or null, prompt: saves it and starts it once
    local saved
    jq -n --arg name "$1" --argjson account "$2" --arg prompt "$3" --arg project "$project" '{
        name: $name,
        prompt: $prompt,
        agent: {
            provider: "Codex",
            account: $account,
            target: {repository: $project, directory: $project, channel: null},
            surface: "Chat",
            model: null,
            permission_mode: null,
            reasoning_effort: null
        },
        schedule: {pattern: {daily: {hour: 9, minute: 0}}, timezone: "America/Vancouver"},
        session_mode: "fresh",
        precheck: null
    }' >"$notes/definition.json"
    saved=$("$ne" cli --json automation create --definition "$notes/definition.json")
    "$ne" cli automation run-now "$(jq -r .data.automation.id <<<"$saved")" \
        --execution-revision "$(jq -r .data.automation.execution_revision <<<"$saved")" \
        --request-id "$(cat /proc/sys/kernel/random/uuid)" --confirm >"$notes/run-now.txt" 2>&1 ||
        cat "$notes/run-now.txt" >&2
}

for home in .codex "$alternate"; do
    "$ne" env sh -c 'set -e; mkdir -p "$HOME/$1"; chmod 700 "$HOME/$1"
        touch "$HOME/$1/fixture-rollouts" "$HOME/$1/fixture-enforce-usage"
        echo 2 >"$HOME/$1/fixture-turn-pause"' sh "$home"
done
limits .codex 100 2
limits "$alternate" 40 1
"$ne" env sh -c 'echo first@invalid >"$HOME/.codex/fixture-account-email"
    echo second@invalid >"$HOME/$1/fixture-account-email"' sh "$alternate"
accounts() {
    "$ne" cli --json account list | jq -r '.data.accounts[] | select(.provider == "codex") | .id'
}
if [ "$(accounts | wc -l)" -lt 2 ]; then
    "$ne" cli account link codex "~/$alternate" >/dev/null
fi
"$ne" cli account default codex codex/system >/dev/null
for account in $(accounts); do
    "$ne" cli account info --account "$account" --refresh >/dev/null
done

"$ne" cli project open "$project" >/dev/null
automation 'Release notes' '"codex/system"' 'Draft the release notes from the merged changes.'
automation 'Daily risk review' null "Review the day's changes and summarize risks."
# A run that goes through takes a few seconds.
sleep 20
"$ne" cli automation history >"$notes/history.txt" 2>&1 || :

"$ne" drive click Automations >/dev/null
"$ne" drive wait 'Release notes' --timeout 30 >/dev/null
sleep 2
shot list
show() { # automation: selects it, and opens its run
    "$ne" drive click "Select automation $1" >/dev/null
    sleep 3
    "$ne" drive click ' · Manual · ' >/dev/null
    sleep 3
}
show 'Release notes'
shot named
"$ne" drive click 'Back to Automations' >/dev/null
sleep 2
show 'Daily risk review'
shot auto
"$ne" drive click 'Back to Daily risk review' >/dev/null
sleep 2
"$ne" drive click Edit >/dev/null
sleep 2
shot edit
