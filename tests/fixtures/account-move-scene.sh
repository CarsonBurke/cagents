#!/bin/bash
# Native evidence for moving a started chat to another account that the person
# picks, using only the offline Codex `tool-rows` peer and two fixture account
# homes. Start with --codex tool-rows. A pair steps file can run
#   CAGENTS_EVIDENCE_TASK=$task "$tool/tests/fixtures/account-move-scene.sh" WIDTH
# where WIDTH is the session's --width.
#
# Both accounts have room. The chat finishes one turn on the first. Then:
#   rest    the pointer is on the account under the message box.
#   picker  it was pressed. A build from before the move shows no list.
#   picked  the second account was picked, and nothing was sent yet.
#   moved   the next message went there.
set -euo pipefail
. "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
require_fixture_home CODEX_HOME "$CAGENTS_EVIDENCE_TASK/fixture/home/.codex"
width=${1:?usage: account-move-scene.sh WIDTH}
case $width in *[!0-9]*) exit 2 ;; esac
here=$(cd "$(dirname "$0")" && pwd)
ne=${CAGENTS_EVIDENCE_COMMAND:-$here/../../scripts/native-evidence}
: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"
alternate=alt-codex
require_fixture_home CODEX_HOME "$CAGENTS_EVIDENCE_TASK/fixture/home/$alternate"
project=$CAGENTS_EVIDENCE_TASK/fixture/home/project

limits() { # HOME-relative Codex home, weekly % used, days to its reset
    "$ne" env sh -c 'now=$(date +%s)
        allowed=true
        [ "$2" -lt 100 ] || allowed=false
        printf "{\"ordinaryUsageAllowed\":$allowed,\"rateLimits\":{\"limitId\":\"codex\",\"planType\":\"plus\",\"primary\":{\"usedPercent\":5,\"windowDurationMins\":300,\"resetsAt\":%s},\"secondary\":{\"usedPercent\":%s,\"windowDurationMins\":10080,\"resetsAt\":%s}}}\n" \
            "$((now + 4 * 3600))" "$2" "$((now + $3 * 86400))" >"$HOME/$1/fixture-rate-limits.json"' sh "$1" "$2" "$3"
}
refresh() { # Record each login and its allowance in the daemon's cache.
    for account in $("$ne" cli --json account list | jq -r '.data.accounts[] | select(.provider == "codex") | .id'); do
        "$ne" cli account info --account "$account" --refresh >/dev/null
    done
}

for home in .codex "$alternate"; do
    "$ne" env sh -c 'set -e; mkdir -p "$HOME/$1"; chmod 700 "$HOME/$1"
        touch "$HOME/$1/fixture-rollouts" "$HOME/$1/fixture-user-items"
        echo 2 >"$HOME/$1/fixture-turn-pause"' sh "$home"
done
limits .codex 60 5
limits "$alternate" 40 1
"$ne" env sh -c 'echo first@invalid >"$HOME/.codex/fixture-account-email"
    echo second@invalid >"$HOME/$1/fixture-account-email"' sh "$alternate"
if [ "$("$ne" cli --json account list | jq -r '.data.accounts[] | select(.provider == "codex") | .id' | wc -l)" -lt 2 ]; then
    "$ne" cli account link codex "~/$alternate" >/dev/null
fi
"$ne" cli account default codex codex/system >/dev/null
refresh

notes=${CAGENTS_EVIDENCE_NOTES:-$CAGENTS_EVIDENCE_TASK/scene-${SIDE:-side}-account-move}
require_fixture_home CAGENTS_EVIDENCE_NOTES "$notes"
mkdir -p "$notes"
step() {
    echo "== $1" >&2
    "$ne" drive observe >"$notes/$1.txt" 2>&1 || :
}
account() { # the middle of the account under the message box
    # A build from before the move only names it there, without a control.
    "$ne" drive observe 2>/dev/null | python3 -I -c '
import re, sys
found = {}
for line in sys.stdin:
    at = re.search(r"\[[at]\d+\]\s+(\d+),\s+(\d+)\s+(\d+)x(\d+)\s+(.*)", line)
    if not at:
        continue
    x, y, w, h = map(int, at.groups()[:4])
    if re.search(r"Choose an account, |Account: ", at[5]):
        found["control"] = x + w // 2, y + h // 2
    elif y > 800 and re.search(r"(first|second)@invalid", at[5]):
        found["text"] = x + w // 2, y + h // 2
place = found.get("control") or found.get("text")
if place:
    print("%d,%d" % place)'
}
point() { # at the account, long enough for its tooltip
    local at
    at=$(account)
    [ -n "$at" ] || { step no-account; echo 'Could not find the account.' >&2; return 1; }
    "$ne" drive hover 1,1 >/dev/null
    "$ne" drive hover "$at" >/dev/null
    sleep 2
}
shot() {
    "$ne" shot "move-$1"
    step "$1"
}
send() { # text: type into the focused composer and send it
    "$ne" drive type "$1" >/dev/null
    if "$ne" drive observe 2>/dev/null | rg -F 'No model matches' >/dev/null; then
        "$ne" drive key Escape >/dev/null
        "$ne" drive wait 'No model matches' --gone --timeout 10 >/dev/null
        "$ne" drive type "$1" >/dev/null
    fi
    "$ne" drive key Return >/dev/null
}

# The app reads both accounts' figures at startup; close it first, as
# relaunch refuses while its window is open.
"$ne" drive click "$((width - 33)),21" >/dev/null
"$ne" drive wait Projects --gone --timeout 20 >/dev/null || :
sleep 1
"$ne" relaunch >/dev/null 2>&1 &
"$ne" drive wait Projects --timeout 60 >/dev/null
"$ne" cli project open "$project" >/dev/null
"$ne" cli channel spawn --repository "$project" --title 'Release notes' >/dev/null
"$ne" drive wait 'Open channel Release notes' --timeout 30 >/dev/null
"$ne" drive click 'Open channel Release notes' >/dev/null
"$ne" drive key ctrl+m >/dev/null
"$ne" drive wait 'Fixture Codex' --timeout 20 >/dev/null
"$ne" drive click 'Fixture Codex' >/dev/null
"$ne" drive wait 'Whichever its settings choose' --gone --timeout 20 >/dev/null
if "$ne" drive observe 2>/dev/null | rg -F 'Source control' >/dev/null; then
    "$ne" drive key alt+i >/dev/null
fi
# How much of the conversation the provider read, for the picker to say.
"$ne" env sh -c 'printf "%s" "{\"name\":\"Notes\",\"answer\":\"The notes cover the new account menu and two fixes.\",\"items\":[],\"tokenUsage\":{\"last\":{\"inputTokens\":184000,\"cachedInputTokens\":150000,\"outputTokens\":600,\"totalTokens\":184600},\"total\":{\"inputTokens\":184000,\"totalTokens\":184600},\"modelContextWindow\":258000}}" >"$HOME/.codex/fixture-turn.json"
    cp "$HOME/.codex/fixture-turn.json" "$HOME/$1/fixture-turn.json"' sh "$alternate"
send 'Draft the release notes.'
"$ne" drive wait 'two fixes' --timeout 45 >/dev/null
sleep 2

point
shot rest

"$ne" drive click "$(account)" >/dev/null
sleep 2
shot picker
if ! "$ne" drive observe 2>/dev/null | rg -F 'Manage accounts' >/dev/null; then
    echo 'This build offers no other account for a started chat.' >&2
    exit 0
fi
"$ne" drive click 'second@invalid' >/dev/null
sleep 1
point
shot picked

at=$(account)
"$ne" drive click "${at%,*},$((${at#*,} - 45))" >/dev/null
send 'Add the upgrade steps.'
sleep 12
point
shot moved
# What the chat said before came with it.
if ! "$ne" env sh -c 'ls "$HOME/$1"/sessions/*/*/*/rollout-*.jsonl' sh "$alternate" >"$notes/history.txt" 2>&1 ||
    ! rg -F 'two fixes' "$notes/moved.txt" >/dev/null; then
    echo 'The chat moved without its history.' >&2
    exit 1
fi
