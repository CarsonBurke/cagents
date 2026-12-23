#!/bin/bash
# Native evidence for the Accounts pane: two offline Codex accounts (from
# account-usage-scene.sh) with ten days of invented usage history behind their
# figures (from account-history.py), shown in the status bar's account
# switcher and in the Accounts pane, as cagents chooses the account new chats
# start on and as the reader does. Claude Code's own login, whose check fails,
# shows a row without figures.
#
# Start with --codex tool-rows --height 900; a pair steps file can run
#   CAGENTS_EVIDENCE_TASK=$task "$tool/tests/fixtures/accounts-pane-scene.sh" capture
# For each theme in THEMES (default "light dark") it relaunches the app on
# fresh figures and fresh history and takes its shots, named after WIDTH (the
# session's --width, default 1500) and the theme, such as 1500-dark-pane:
#   switcher  the status bar's Codex switcher while cagents chooses
#   pane      the pane while cagents chooses
#   history   the pane after pressing Codex's usage history control, where
#             the side has one: hidden where history shows by default, shown
#             where it doesn't
#   menu      the actions menu of first@invalid, the account running out
#   chosen    the pane once the reader chose it for new chats
# CODEX_FIGURES sets the accounts' figures, as for account-usage-scene.sh.
set -euo pipefail
. "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
[ "${1:-}" = capture ] || { echo 'usage: accounts-pane-scene.sh capture' >&2; exit 2; }
here=$(cd "$(dirname "$0")" && pwd)
ne=${CAGENTS_EVIDENCE_COMMAND:-$here/../../scripts/native-evidence}
: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"
width=${WIDTH:-1500}
notes=$CAGENTS_EVIDENCE_TASK/scene-${SIDE:-side}-accounts-pane
require_fixture_home CAGENTS_EVIDENCE_NOTES "$notes"
mkdir -p "$notes"

"$here/account-usage-scene.sh" prepare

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
# A wait that the accessibility tree and OCR both miss leaves what was on
# screen beside the shots and goes on, rather than ending the capture.
await() {
    "$ne" drive wait "$@" >/dev/null && return
    step "unread-${theme:-start}-${1//[^A-Za-z]/}"
    "$ne" shot "$width-${theme:-start}-unread-${1//[^A-Za-z]/}" >/dev/null || :
}
# Whether a control of that accessible name is on screen.
has() {
    "$ne" drive wait "$1" --timeout 3 >/dev/null 2>&1
}
locate() { # condition point: the point, from the first run read on screen
    # meeting the condition, both Python expressions over text, x, y, w, h
    "$ne" drive --json observe 2>/dev/null | python3 -I -c 'import json, sys
for run in json.load(sys.stdin)["runs"]:
    text, x, y, w, h = run["text"].strip(), run["x"], run["y"], run["width"], run["height"]
    if eval(sys.argv[1]):
        print(",".join("%d" % value for value in eval(sys.argv[2])))
        break' "$1" "$2" || :
}
codex_ids() {
    "$ne" cli --json account list | jq -r '.data.accounts[] | select(.provider == "codex") | .id'
}
relaunch() { # theme
    if "$ne" drive observe 2>/dev/null | rg -F Projects >/dev/null; then
        "$ne" drive click "$((width - 33)),21" >/dev/null
        await Projects --gone --timeout 20
        sleep 1
    fi
    "$ne" env sh -c 'set -e
        settings=$XDG_CONFIG_HOME/cagents-development/settings.toml
        mkdir -p "${settings%/*}"
        touch "$settings"
        sed -i "/^app_theme *=/d" "$settings"
        # Each theme starts with no choice of what history to show.
        sed -i "/^\[usage_history\]/,/^\$/{/^[a-z_-]* *= *\(true\|false\)/d}" "$settings"
        printf "app_theme = \"%s\"\n%s\n" "$1" "$(cat "$settings")" >"$settings"' sh "$1"
    # Fresh figures, checked into the cache the app starts from, and the
    # history leading up to them; cagents chooses the account.
    "$here/account-usage-scene.sh" prepare
    "$ne" cli account default codex automatic >/dev/null
    for account in $(codex_ids); do
        "$ne" cli account info --account "$account" --refresh >/dev/null
    done
    "$ne" env sh -c 'python3 -I "$1" "$XDG_CACHE_HOME/cagents-development"' \
        sh "$here/account-history.py"
    "$ne" relaunch >/dev/null 2>&1 &
    await Projects --timeout 60
}
open_pane() {
    # The status bar's Codex chip opens the switcher. Its pop-out button is
    # out of reach of the accessibility tree, so the pane opens from the
    # workspace's Codex button instead.
    "$ne" drive click 190,886 >/dev/null
    await 'second@invalid' --timeout 10
    sleep 2
    shot switcher keep-pointer
    "$ne" drive key Escape >/dev/null
    sleep 1
    "$ne" drive click 'Codex · Account available · Manage accounts' >/dev/null || :
    await 'Add account' --timeout 15
    sleep 2
}

for theme in ${THEMES:-light dark}; do
    relaunch "$theme"
    sleep 3
    open_pane
    shot pane
    if has 'Codex usage history'; then
        "$ne" drive click 'Codex usage history' >/dev/null
        sleep 2
        shot history
        # The chart names the accounts too, so it goes before their rows are
        # looked for.
        if has 'back and ahead'; then
            "$ne" drive click 'Codex usage history' >/dev/null
            sleep 1
        fi
    fi
    # The first account's actions, beside its name at the row's right end.
    row=$(locate 'text.startswith("first@invalid") and x > 250' "$width - 45, y + h / 2")
    "$ne" drive click "${row:-$((width - 45)),420}" >/dev/null
    # Before this pane's redesign, the item was "Set as default".
    choose='Use for new chats'
    has "$choose" || choose='Set as default'
    await "$choose" --timeout 10
    sleep 1
    shot menu
    # The reader chooses it, though it is running out.
    "$ne" drive click "$choose" >/dev/null || :
    sleep 3
    shot chosen
done
