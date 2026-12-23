#!/bin/bash
# Native evidence for how each summary of an account's usage leads: the chat
# footer's ring, the status bar's chip, and the rows of the composer's account
# picker and of the status bar's account switcher. Two offline Codex accounts
# with invented figures: the first has spent most of its 5-hour window and
# little of its week, the second the reverse.
#
# Start with --codex tool-rows --height 900; a pair steps file can run
#   CAGENTS_EVIDENCE_TASK=$task "$tool/tests/fixtures/account-usage-scene.sh" capture WIDTH
# where WIDTH is the session's --width. It links the second account, then for
# each theme in THEMES (default "light dark") relaunches the app on fresh
# figures, so its startup probe reads both accounts, and takes its shots: the
# draft, the composer's picker opened from the keyboard, and the status bar's
# switcher. Shots are named after the width and theme, such as
# 1200-dark-picker. `prepare` only links the account and writes the figures.
set -euo pipefail
. "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
require_fixture_home CODEX_HOME "$CAGENTS_EVIDENCE_TASK/fixture/home/.codex"
scene=${1:?usage: account-usage-scene.sh prepare|capture WIDTH}
case $scene in prepare|capture) ;; *) exit 2 ;; esac
here=$(cd "$(dirname "$0")" && pwd)
ne=${CAGENTS_EVIDENCE_COMMAND:-$here/../../scripts/native-evidence}
: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"
fixture=$CAGENTS_EVIDENCE_TASK/fixture
alternate=alt-codex
require_fixture_home CODEX_HOME "$fixture/home/$alternate"

limits() { # HOME-relative Codex home, 5-hour % used, weekly % used
    "$ne" env sh -c 'now=$(date +%s)
        printf "{\"ordinaryUsageAllowed\":true,\"rateLimits\":{\"limitId\":\"codex\",\"planType\":\"plus\",\"primary\":{\"usedPercent\":%s,\"windowDurationMins\":300,\"resetsAt\":%s},\"secondary\":{\"usedPercent\":%s,\"windowDurationMins\":10080,\"resetsAt\":%s}}}\n" \
            "$2" "$((now + 2 * 3600 + 14 * 60 + 30))" "$3" "$((now + 5 * 86400 + 1800))" >"$HOME/$1/fixture-rate-limits.json"' sh "$1" "$2" "$3"
}
# CODEX_FIGURES, four numbers, replaces the figures' percentages used: the
# first account's 5-hour and weekly windows, then the second's.
figures() {
    local used
    read -ra used <<<"${CODEX_FIGURES:-95 20 10 70}"
    [ "${#used[@]}" -eq 4 ] || { echo "CODEX_FIGURES takes four numbers, not '${CODEX_FIGURES:-}'" >&2; exit 2; }
    limits .codex "${used[0]}" "${used[1]}"
    limits "$alternate" "${used[2]}" "${used[3]}"
}

prepare() {
    for home in .codex "$alternate"; do
        "$ne" env sh -c 'set -e; mkdir -p "$HOME/$1"; chmod 700 "$HOME/$1"' sh "$home"
    done
    figures
    "$ne" env sh -c 'echo first@invalid >"$HOME/.codex/fixture-account-email"
        echo second@invalid >"$HOME/$1/fixture-account-email"' sh "$alternate"
    if [ "$("$ne" cli --json account list | jq -r '.data.accounts[] | select(.provider == "codex") | .id' | wc -l)" -lt 2 ]; then
        "$ne" cli account link codex "~/$alternate" >/dev/null
    fi
}
prepare
[ "$scene" = prepare ] && exit 0

width=${2:?name the session width}
notes=$CAGENTS_EVIDENCE_TASK/scene-${SIDE:-side}-account-usage
require_fixture_home CAGENTS_EVIDENCE_NOTES "$notes"
mkdir -p "$notes"
step() {
    echo "== $1" >&2
    "$ne" drive observe >"$notes/$1.txt" 2>&1 || :
}
shot() { # name [leave the pointer where it is]
    if [ -z "${2:-}" ]; then "$ne" drive hover 1,1 >/dev/null; fi
    sleep 1
    "$ne" shot "$width-$theme-$1"
    step "$width-$theme-$1"
}
# A wait that OCR may miss leaves what was on screen beside the shots and
# goes on, rather than ending the capture.
await() {
    "$ne" drive wait "$@" >/dev/null && return
    step "unread-${theme:-start}-${1//[^A-Za-z]/}"
    "$ne" shot "$width-${theme:-start}-unread-${1//[^A-Za-z]/}" >/dev/null || :
}
dismiss_inspector() {
    if "$ne" drive observe 2>/dev/null | rg -F 'Source control' >/dev/null; then
        "$ne" drive key alt+i >/dev/null
        await 'Source control' --gone --timeout 10
    fi
}
relaunch() { # theme
    # The app reads its theme only at startup; close it first, as relaunch
    # refuses while its window is open.
    "$ne" drive click "$((width - 33)),21" >/dev/null
    await Projects --gone --timeout 20
    sleep 1
    "$ne" env sh -c 'set -e
        settings=$XDG_CONFIG_HOME/cagents-development/settings.toml
        mkdir -p "${settings%/*}"
        touch "$settings"
        sed -i "/^app_theme *=/d" "$settings"
        printf "app_theme = \"%s\"\n%s\n" "$1" "$(cat "$settings")" >"$settings"' sh "$1"
    # Fresh figures, checked into the cache the app starts from.
    figures
    for account in $("$ne" cli --json account list | jq -r '.data.accounts[] | select(.provider == "codex") | .id'); do
        "$ne" cli account info --account "$account" --refresh >/dev/null
    done
    "$ne" relaunch >/dev/null 2>&1 &
    await Projects --timeout 60
}
open_codex_draft() { # with the project's own new-chat button
    # Selecting the project shows its row's buttons.
    "$ne" drive click 44,108 >/dev/null
    sleep 1
    "$ne" drive hover 70,108 >/dev/null
    sleep 1
    "$ne" drive click 174,108 >/dev/null
    # The draft's composer. Builds differ in what they call an untitled chat.
    await Message --timeout 30
    dismiss_inspector
}

"$ne" cli project open "$fixture/home/project" >/dev/null
for theme in ${THEMES:-light dark}; do
    relaunch "$theme"
    open_codex_draft
    # Both accounts' figures come from the cache the app started from.
    sleep 3
    shot draft

    # From the keyboard: the account shortcut opens the composer's picker,
    # and the arrow keys move through its rows.
    "$ne" drive click "$(((260 + width) / 2)),814" >/dev/null
    "$ne" drive key ctrl+e >/dev/null
    await 'second@invalid' --timeout 10
    "$ne" drive key Down >/dev/null
    shot picker
    "$ne" drive key Escape >/dev/null
    sleep 1

    # The status bar's chip, which follows the Claude one, and the switcher
    # it opens.
    "$ne" drive click 190,886 >/dev/null
    await 'second@invalid' --timeout 10
    shot switcher keep-pointer
    "$ne" drive key Escape >/dev/null
done
