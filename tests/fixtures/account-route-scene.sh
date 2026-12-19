#!/bin/bash
# Native evidence for which account new native chats start on when Codex
# chooses its account automatically, using only the offline Codex `tool-rows`
# peer and two fixture account homes.
#
# Start with --codex tool-rows. Prepare a new task once: start a side, run
# this as `prepare`, stop, then save-seed, so the linked second account,
# automatic routing and both accounts' usage are present when the app starts.
# Then, in each session:
#   CAGENTS_EVIDENCE_TASK=$task tests/fixtures/account-route-scene.sh capture
#
# The first account has most of its weekly allowance left, resetting in five
# days; the second has less, resetting tomorrow, so more of the second's
# would expire unused. The scene opens two drafts in one channel, sends the
# first, then the second before the first has finished its turn, and shots
# each conversation's account once both have started.
set -euo pipefail
. "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
require_fixture_home CODEX_HOME "$CAGENTS_EVIDENCE_TASK/fixture/home/.codex"
scene=${1:?usage: account-route-scene.sh prepare|capture}
case $scene in prepare|capture) ;; *) exit 2 ;; esac
here=$(cd "$(dirname "$0")" && pwd)
ne=${CAGENTS_EVIDENCE_COMMAND:-$here/../../scripts/native-evidence}
: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"
alternate=alt-codex
require_fixture_home CODEX_HOME "$CAGENTS_EVIDENCE_TASK/fixture/home/$alternate"

limits() { # HOME-relative Codex home, weekly % used, days to its reset
    "$ne" env sh -c 'now=$(date +%s)
        printf "{\"ordinaryUsageAllowed\":true,\"rateLimits\":{\"limitId\":\"codex\",\"planType\":\"plus\",\"primary\":{\"usedPercent\":5,\"windowDurationMins\":300,\"resetsAt\":%s},\"secondary\":{\"usedPercent\":%s,\"windowDurationMins\":10080,\"resetsAt\":%s}}}\n" \
            "$((now + 4 * 3600))" "$2" "$((now + $3 * 86400))" >"$HOME/$1/fixture-rate-limits.json"' sh "$1" "$2" "$3"
}
refresh() { # Record each login and its allowance in the daemon's cache.
    for account in $("$ne" cli --json account list | jq -r '.data.accounts[] | select(.provider == "codex") | .id'); do
        "$ne" cli account info --account "$account" --refresh >/dev/null
    done
}

if [ "$scene" = prepare ]; then
    for home in .codex "$alternate"; do
        "$ne" env sh -c 'set -e; mkdir -p "$HOME/$1"; chmod 700 "$HOME/$1"
            echo 4 >"$HOME/$1/fixture-turn-pause"' sh "$home"
    done
    limits .codex 10 5
    limits "$alternate" 40 1
    "$ne" env sh -c 'echo first@invalid >"$HOME/.codex/fixture-account-email"
        echo second@invalid >"$HOME/$1/fixture-account-email"' sh "$alternate"
    "$ne" cli account link codex "~/$alternate" >/dev/null
    "$ne" cli account default codex automatic >/dev/null
    refresh
    exit 0
fi

notes=${CAGENTS_EVIDENCE_NOTES:-$CAGENTS_EVIDENCE_TASK/scene-${SIDE:-side}-account-route}
require_fixture_home CAGENTS_EVIDENCE_NOTES "$notes"
mkdir -p "$notes"
step() {
    echo "== $1" >&2
    "$ne" drive observe >"$notes/$1.txt" 2>&1 || :
}
shot() {
    "$ne" drive hover 1,1 >/dev/null
    sleep 1
    "$ne" shot "route-$1"
    step "$1"
}
locate() { # regex -> centre of the last matching text run
    "$ne" drive observe 2>/dev/null |
        sed -nE "/$1/s/^ *\[t[0-9]+\] +([0-9]+), +([0-9]+) +([0-9]+)x([0-9]+).*/\1 \2 \3 \4/p" |
        tail -1 | awk '{printf "%d,%d", $1 + $3 / 2, $2 + $4 / 2}'
}
draft() { # Open a Codex draft in the focused channel.
    "$ne" drive key ctrl+m >/dev/null
    "$ne" drive wait 'Fixture Codex' --timeout 20 >/dev/null
    "$ne" drive click 'Fixture Codex' >/dev/null
    "$ne" drive wait 'Whichever its settings choose' --gone --timeout 20 >/dev/null
    if "$ne" drive observe 2>/dev/null | rg -F 'Source control' >/dev/null; then
        "$ne" drive key alt+i >/dev/null
    fi
}
send() { # text: type into the focused draft's composer and send it
    "$ne" drive type "$1" >/dev/null
    if "$ne" drive observe 2>/dev/null | rg -F 'No model matches' >/dev/null; then
        "$ne" drive key Escape >/dev/null
        "$ne" drive wait 'No model matches' --gone --timeout 10 >/dev/null
        "$ne" drive type "$1" >/dev/null
    fi
    "$ne" drive key Return >/dev/null
}

# Fresh figures, read before the first send.
limits .codex 10 5
limits "$alternate" 40 1
refresh
project=$CAGENTS_EVIDENCE_TASK/fixture/home/project
"$ne" cli project open "$project" >/dev/null
"$ne" cli channel spawn --repository "$project" --title 'Account routing fixture' >/dev/null
"$ne" drive wait routing --timeout 30 >/dev/null
"$ne" drive click routing >/dev/null
draft
step first-draft
shot first-draft
send 'Summarize the project layout.'
sleep 2
draft
send 'List the open questions.'
if ! "$ne" drive wait 'Done' --timeout 45 >/dev/null; then
    step turn-missing
    echo "No turn finished; see $notes/turn-missing.txt" >&2
    exit 1
fi
sleep 6
shot both-started
"$ne" cli --json chat list 2>/dev/null >"$notes/chats.json" || :
