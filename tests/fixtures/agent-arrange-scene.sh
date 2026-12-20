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
#   mid-drag    after dragging release.md's right resize handle wider while
#               `pane width 0.75` lands mid-drag: the person's dragged width
#               wins on release rather than jumping to 0.75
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

# Compute the exact right edge (in logical pixels) of pane 0 (`release.md`)
# from `drive observe`: each editor pane toolbar wraps its row in
# `design::TOOLBAR_INSET` (12 px), so the rightmost `[aN]` button in pane 0's
# toolbar (left of `plan.md`'s toolbar label) ends 12 px left of the splitter.
pane0_right_edge() {
    "$ne" drive observe 2>/dev/null | python3 -I -c '
import re, sys
toolbar_nodes = []
plan_x = None
line_re = re.compile(r"^\s*\[([at]\d+)\]\s+(\d+),\s*(\d+)\s+(\d+)x(\d+)\s+(.*)$")
for line in sys.stdin:
    m = line_re.match(line)
    if not m:
        continue
    tag, x, y, w, h, rest = m.group(1), int(m.group(2)), int(m.group(3)), int(m.group(4)), int(m.group(5)), m.group(6)
    if 44 <= y <= 105:
        if "plan.md" in rest and (plan_x is None or x < plan_x):
            plan_x = x
        if tag.startswith("a") and h <= 44:
            toolbar_nodes.append((x, y, w, h, rest))
if plan_x is None:
    sys.exit(1)
left_edges = [x + w for (x, _, w, _, _) in toolbar_nodes if x + w < plan_x]
if not left_edges:
    sys.exit(1)
print(max(left_edges) + 12)
'
}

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

# Mid-drag check: drag release.md's right resize handle wider (+160 px, ~46%),
# land a CLI `pane width 0.75` while the pointer is still held, and confirm the
# person's dragged width wins on release.
vptr=${VPTR:-}
if [ -z "$vptr" ] || [ ! -x "$vptr" ]; then
    for candidate in \
        "$HOME/.local/lib/niri-harness/build/vptr" \
        "${CAGENTS_EVIDENCE_REAL_HOME:-$HOME}/.local/lib/niri-harness/build/vptr"; do
        if [ -x "$candidate" ]; then
            vptr=$candidate
            break
        fi
    done
fi
if [ -n "$vptr" ] && [ -x "$vptr" ]; then
    # Click release.md's tab first so the strip is scrolled to 0 and pane 0 is
    # fully visible.
    "$ne" drive click 'release.md' >/dev/null 2>&1 || :
    sleep 1
    if before_edge=$(pane0_right_edge); then
        handle_x=$((before_edge - 1))
        log "mid-drag starting at splitter x=$handle_x (pane0 right edge=$before_edge)"
        "$ne" nested sh -c 'NIRI_HARNESS_INJECT_DISPLAY=$WAYLAND_DISPLAY exec "$@"' sh \
            "$vptr" a "$handle_x" 400 \; w 120 \; d left \; w 100 \; \
            r 20 0 \; w 25 \; r 20 0 \; w 25 \; r 20 0 \; w 25 \; r 20 0 \; w 25 \; \
            r 20 0 \; w 25 \; r 20 0 \; w 25 \; r 20 0 \; w 25 \; r 20 0 \; w 25 \; \
            w 2800 \; u left >/dev/null 2>&1 &
        drag_pid=$!
        sleep 1.4
        cli pane width 0.75 --pane "${pane[release]}" || log "mid-drag pane width refused"
        wait "$drag_pid" || log "vptr drag exited non-zero"
        sleep 2
        if after_edge=$(pane0_right_edge); then
            log "mid-drag settled pane0 right edge: before=$before_edge after=$after_edge (delta=$((after_edge - before_edge)))"
        else
            log "could not read pane0 right edge after drag"
        fi
        shot mid-drag
    else
        log "could not locate pane0 splitter edge from drive observe"
    fi
else
    log "vptr injector not available; skipping mid-drag check"
fi

log done
