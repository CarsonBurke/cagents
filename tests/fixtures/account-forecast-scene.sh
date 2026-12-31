#!/bin/bash
# Native evidence for the accounts pane's forecasts: two offline Codex
# accounts (from account-usage-scene.sh) with ten days of invented usage
# history behind their figures (from account-history.py), shown in the status
# bar's accounts menu and in the Accounts pane.
#
# Start with --codex tool-rows --width 1500 --height 900; a pair steps file
# can run
#   CAGENTS_EVIDENCE_TASK=$task "$tool/tests/fixtures/account-forecast-scene.sh" capture
# For each theme in THEMES (default "light dark") it relaunches the app on
# fresh figures and fresh history, and takes its shots: the
# accounts menu, the details of first@invalid in it, the pane, and the pane with the pointer over its chart where the side draws
# one; where the side has them, the pane at a week either side of now and
# filtered to Codex by its provider chip. Shots are named after the theme,
# such as dark-pane. CODEX_FIGURES sets the accounts' figures, as for
# account-usage-scene.sh.
set -euo pipefail
. "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
[ "${1:-}" = capture ] || { echo 'usage: account-forecast-scene.sh capture' >&2; exit 2; }
here=$(cd "$(dirname "$0")" && pwd)
ne=${CAGENTS_EVIDENCE_COMMAND:-$here/../../scripts/native-evidence}
: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"
width=${WIDTH:-1500}
notes=$CAGENTS_EVIDENCE_TASK/scene-${SIDE:-side}-account-forecast
require_fixture_home CAGENTS_EVIDENCE_NOTES "$notes"
mkdir -p "$notes"

# Both accounts, linked, with their figures written.
"$here/account-usage-scene.sh" prepare

step() {
    echo "== $1" >&2
    "$ne" drive observe >"$notes/$1.txt" 2>&1 || :
}
shot() { # name [leave the pointer where it is]
    if [ -z "${2:-}" ]; then "$ne" drive hover 1,1 >/dev/null; fi
    sleep 1
    "$ne" shot "$theme-$1"
    step "$theme-$1"
}
await() {
    "$ne" drive wait "$@" >/dev/null && return
    step "unread-${theme:-start}-${1//[^A-Za-z]/}"
    "$ne" shot "${theme:-start}-unread-${1//[^A-Za-z]/}" >/dev/null || :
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
        printf "app_theme = \"%s\"\n%s\n" "$1" "$(cat "$settings")" >"$settings"' sh "$1"
    # Fresh figures, checked into the cache the app starts from, and the
    # history leading up to them.
    "$here/account-usage-scene.sh" prepare
    for account in $("$ne" cli --json account list | jq -r '.data.accounts[] | select(.provider == "codex") | .id'); do
        "$ne" cli account info --account "$account" --refresh >/dev/null
    done
    "$ne" env sh -c 'python3 -I "$1" "$XDG_CACHE_HOME/cagents-development"' \
        sh "$here/account-history.py"
    "$ne" relaunch >/dev/null 2>&1 &
    await Projects --timeout 60
}

for theme in ${THEMES:-light dark}; do
    relaunch "$theme"
    sleep 3
    # The status bar's account control, at its left end, opens the menu.
    "$ne" drive click 40,886 >/dev/null
    await 'second@invalid' --timeout 10
    sleep 2
    shot menu keep-pointer
    # An account's row opens its details, with the forecast. The bar names an
    # account too, so the row is looked for above it.
    row=$(locate 'text.startswith("first@invalid") and x < 400 and y < 870' 'x + w / 2, y + h / 2')
    if [ -n "$row" ]; then
        "$ne" drive click "$row" >/dev/null
        await 'All accounts' --timeout 10
        sleep 1
        shot details keep-pointer
        "$ne" drive click 'All accounts' >/dev/null
        await 'Manage' --timeout 10
    fi
    # Manage, at the right end of the menu's title row, opens the pane.
    "$ne" drive click 'Manage accounts' >/dev/null
    await 'Add account' --timeout 15
    sleep 2
    shot pane
    # Over the chart, where this side draws one: left of its now rule.
    now=$(locate 'text.lower() == "now"' 'x - 140, y + 60')
    if [ -n "$now" ]; then
        "$ne" drive hover "$now" >/dev/null
        shot pane-hover keep-pointer
    fi
    # Where this side has them: a week either side of now, from the toggle
    # under the chart, whose unselected half the text reader may not read.
    # The halves' labels are as wide as each other, so the second's centre
    # is a label and its button's padding to the right of the first's.
    toggle=$(locate "\"days\" in text and x > $width - 300" 'x + w / 2, y + h / 2, w')
    if [ -n "$toggle" ]; then
        IFS=, read -r x y w <<<"$toggle"
        "$ne" drive click "$((x + w + 17)),$y" >/dev/null
        sleep 1
        shot pane-week
        "$ne" drive click "$x,$y" >/dev/null
    fi
    # Then only the Codex card, by its provider chip.
    chip=$(locate 'text.startswith("Codex") and y < 140' 'x + w / 2, y + h / 2')
    if [ -n "$chip" ]; then
        "$ne" drive click "$chip" >/dev/null
        sleep 1
        shot pane-codex
        all=$(locate 'text.startswith("All") and y < 140' 'x + w / 2, y + h / 2')
        "$ne" drive click "${all:-295,112}" >/dev/null
    fi
done

# With MEASURE set, the pointer then sweeps the pane where the chart is, three
# times, so a --ui-trace session logs the frames hovering it costs. The sweep
# covers the same points on a side without a chart.
if [ -n "${MEASURE:-}" ]; then
    y=$(locate 'text.lower() == "now"' '0, y + 60')
    y=${y#*,}
    y=${y:-470}
    echo "measure start $(date +%s) y=$y"
    for pass in 1 2 3; do
        for x in $(seq 300 30 1450); do
            "$ne" drive hover "$x,$y" >/dev/null
            sleep 0.2
        done
    done
    "$ne" drive hover 1,1 >/dev/null
    sleep 6
    echo "measure end $(date +%s)"
fi
