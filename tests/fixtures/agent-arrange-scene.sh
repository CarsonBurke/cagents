#!/bin/bash
# A project with three channels, one of them showing three editor panes, which
# the CLI then arranges: a pane moved to the front of its strip, every pane
# sized to a third so the whole strip shows, and a channel moved to the top
# of its project's sidebar list.
#
# Run from a checkout on the build host, with CAGENTS_EVIDENCE_TASK naming a
# scripts/native-evidence task (see "Native evidence" in docs/development.md),
# inside a ready session:
#
#   scripts/native-evidence start after --width 1500
#   tests/fixtures/agent-arrange-scene.sh
#   scripts/native-evidence stop
#
# From a cagents session, give `scripts/native-evidence --remote fw16 pair` a
# steps file that runs it as `CAGENTS_EVIDENCE_TASK=$task
# "$tool/tests/fixtures/agent-arrange-scene.sh"`.
#
# It shoots, with the side's prefix as native-evidence does:
#
#   unarranged  the Review channel as it opens: plan.md, notes.md and
#               release.md left to right, and the sidebar listing Release,
#               Review and Notes newest first
#   arranged    after `pane order`, `pane width` and `channel order`: with
#               this change, release.md first and the three panes a third
#               of the strip each, and Notes at the top of the sidebar list;
#               before it, the CLI refuses the commands and nothing moves
#   mid-drag    the person dragging release.md's edge wider while
#               `pane width` sets it to half
#   after-drag  once the drag lets go: release.md keeps the person's width
set -u
. "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"

here=$(cd "$(dirname "$0")" && pwd)
ne=$here/../../scripts/native-evidence
: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"
project=$CAGENTS_EVIDENCE_TASK/fixture/home/project

log() { printf '== %s arrange %s\n' "$(date +%T)" "$*"; }
shot() {
    "$ne" drive hover 1,1 >/dev/null 2>&1
    sleep 1
    "$ne" shot "$1" >/dev/null && log "shot $1" || log "shot failed: $1"
}
# The value at a dotted path of a `--json` reply's data.
field() {
    python3 -I -c '
import json, sys
value = json.load(sys.stdin)["data"]
for key in sys.argv[1].split("."):
    value = value[key]
print(value)' "$1"
}
cli() { "$ne" cli "$@"; }

mkdir -p "$project"
for file in plan notes release; do
    printf '# %s\n\nWhat the %s covers.\n' "$file" "$file" >"$project/$file.md"
done
git -C "$project" add plan.md notes.md release.md >/dev/null 2>&1
git -C "$project" -c user.name=Fixture -c user.email=fixture@example.invalid \
    commit --quiet -m 'Add the notes' >/dev/null 2>&1 || log "the notes were already committed"

# A fresh fixture has no project open yet; opening one again is harmless.
cli project open "$project" >/dev/null 2>&1 || log "project open failed"
sleep 1
declare -A channel
for title in Notes Review Release; do
    channel[$title]=$(cli --json channel spawn --repository "$project" --title "$title" |
        field channel.id) || log "channel spawn $title failed"
done
declare -A pane
for file in plan notes release; do
    pane[$file]=$(cli --json pane open "$project/$file.md" --channel "${channel[Review]}" |
        field pane) || log "pane open $file failed"
done

opened=
for _ in $(seq 20); do
    sleep 2
    "$ne" drive hover 1,1 >/dev/null 2>&1
    row=$("$ne" drive observe 2>/dev/null | grep -E 'Open channel Review' | head -1 |
        sed -E 's/^ *\[[at][0-9]+\] +([0-9]+), +([0-9]+) +([0-9]+)x([0-9]+).*/\1 \2 \3 \4/' |
        awk '{printf "%d,%d", $1 + $3 / 2, $2 + $4 / 2}')
    [ -n "$row" ] || continue
    "$ne" drive click "$row" >/dev/null 2>&1
    sleep 2
    "$ne" drive observe 2>/dev/null | grep -q 'release.md' || continue
    opened=1
    break
done
[ -n "$opened" ] || log "the Review channel did not show its panes"
shot unarranged

cli pane order --pane "${pane[release]}" --first || log "pane order refused"
# Thirds fill the strip, so all three show at once, each written its own way.
cli pane width 1/3 --pane "${pane[release]}" || log "pane width refused"
cli pane width 33% --pane "${pane[plan]}" || log "pane width refused"
cli pane width 0.34 --pane "${pane[notes]}" || log "pane width refused"
cli channel order --channel "${channel[Notes]}" --first || log "channel order refused"
sleep 3
shot arranged

# The person drags release.md's right edge wider while `pane width` sets it
# to half; once the drag lets go, the person's width stands. In a 1500-wide
# session the strip starts at 261 and each third is 413 wide.
# HOME is the fixture's; the injector is installed in the login's own.
vptr=$(getent passwd "$(id -un)" | cut -d: -f6)/.local/lib/niri-harness/build/vptr
if [ -x "$vptr" ]; then
    steps=()
    for _ in $(seq 12); do steps+=(r 8 0 \; w 12 \;); done
    "$ne" nested sh -c 'NIRI_HARNESS_INJECT_DISPLAY=$WAYLAND_DISPLAY exec "$@"' sh "$vptr" \
        a 675 450 \; w 120 \; d left \; w 80 \; "${steps[@]}" w 4000 \; u left \
        >/dev/null 2>&1 &
    drag=$!
    sleep 2
    cli pane width 1/2 --pane "${pane[release]}" || log "pane width refused mid-drag"
    shot mid-drag
    wait "$drag" || log "the drag did not run"
    sleep 2
    shot after-drag
else
    log "no pointer injector at $vptr; the drag race is not shot"
fi
log done
