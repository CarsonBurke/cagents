#!/bin/bash
# Native evidence for which account new native chats start on when Codex
# chooses its account automatically, using only the offline Codex `tool-rows`
# peer and two fixture account homes.
#
# Start with --codex tool-rows. A pair steps file can run
#   CAGENTS_EVIDENCE_TASK=$task "$tool/tests/fixtures/account-route-scene.sh" capture WIDTH
# where WIDTH is the session's --width. It links the second account, makes
# Automatic the Codex default, relaunches the app on fresh figures so its
# startup probe reads both accounts, and takes its shots. `prepare` only
# links the account and writes the figures.
#
# The first account has most of its weekly allowance left, resetting in five
# days; the second has less, resetting tomorrow, so more of the second's
# would expire unused. The scene sends a Codex draft from each of two
# channels, the second while the first's turn still runs, and shots each
# conversation's account once it has started.
#
# With SPENT_DEFAULT=1 the first account is the provider's default instead of
# Automatic, and has no allowance left for five days. The scene then shots the
# draft, the chat it starts, the Accounts pane and the Accounts settings.
set -euo pipefail
. "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
require_fixture_home CODEX_HOME "$CAGENTS_EVIDENCE_TASK/fixture/home/.codex"
scene=${1:?usage: account-route-scene.sh prepare|capture WIDTH}
case $scene in prepare|capture) ;; *) exit 2 ;; esac
here=$(cd "$(dirname "$0")" && pwd)
ne=${CAGENTS_EVIDENCE_COMMAND:-$here/../../scripts/native-evidence}
: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"
alternate=alt-codex
require_fixture_home CODEX_HOME "$CAGENTS_EVIDENCE_TASK/fixture/home/$alternate"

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

prepare() {
    for home in .codex "$alternate"; do
        "$ne" env sh -c 'set -e; mkdir -p "$HOME/$1"; chmod 700 "$HOME/$1"
            echo 4 >"$HOME/$1/fixture-turn-pause"' sh "$home"
    done
    limits .codex "$([ -n "${SPENT_DEFAULT:-}" ] && echo 100 || echo 10)" 5
    limits "$alternate" 40 1
    "$ne" env sh -c 'echo first@invalid >"$HOME/.codex/fixture-account-email"
        echo second@invalid >"$HOME/$1/fixture-account-email"' sh "$alternate"
    if [ "$("$ne" cli --json account list | jq -r '.data.accounts[] | select(.provider == "codex") | .id' | wc -l)" -lt 2 ]; then
        "$ne" cli account link codex "~/$alternate" >/dev/null
    fi
    if [ -n "${SPENT_DEFAULT:-}" ]; then
        "$ne" cli account default codex codex/system >/dev/null
    else
        "$ne" cli account default codex automatic >/dev/null
    fi
    refresh
}
prepare
[ "$scene" = prepare ] && exit 0
width=${2:?name the session width}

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
draft() { # title: open a channel of that title and pick Codex for its draft
    "$ne" cli channel spawn --repository "$project" --title "$1" >/dev/null
    "$ne" drive wait "Open channel $1" --timeout 30 >/dev/null
    "$ne" drive click "Open channel $1" >/dev/null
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

# The app reads both accounts' figures at startup; close it first, as
# relaunch refuses while its window is open.
"$ne" drive click "$((width - 33)),21" >/dev/null
"$ne" drive wait Projects --gone --timeout 20 >/dev/null || :
sleep 1
"$ne" relaunch >/dev/null 2>&1 &
"$ne" drive wait Projects --timeout 60 >/dev/null
project=$CAGENTS_EVIDENCE_TASK/fixture/home/project
"$ne" cli project open "$project" >/dev/null
# Each chat is sent from a channel of its own, the second while the first's
# turn still runs, and shot once it has started.
draft 'First routed chat'
shot first-draft
send 'Summarize the project layout.'
sleep 3
shot first-started
if [ -n "${SPENT_DEFAULT:-}" ]; then
    # The button names the account's status, which the sides may word apart.
    button=$("$ne" drive observe 2>/dev/null |
        rg -o -m1 'Codex · [^·"]+ · Manage accounts' || :)
    "$ne" drive click "${button:-Codex · Account available · Manage accounts}" >/dev/null
    "$ne" drive wait 'Add account' --timeout 15 >/dev/null || :
    sleep 2
    shot accounts-pane
    "$ne" drive key ctrl+comma >/dev/null
    "$ne" drive wait Accounts --timeout 15 >/dev/null
    "$ne" drive click Accounts >/dev/null
    sleep 2
    shot settings
    exit 0
fi
draft 'Second routed chat'
send 'List the open questions.'
sleep 3
shot second-started
"$ne" cli --json chat list 2>/dev/null >"$notes/chats.json" || :
