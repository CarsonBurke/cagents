#!/bin/bash
# A Claude conversation whose agent shows an HTML report with
# `cagents artifact show`, for native evidence of the page's card.
#
# Run from a checkout on the build host, with CAGENTS_EVIDENCE_TASK naming a
# scripts/native-evidence task (see "Native evidence" in docs/development.md),
# inside a ready session:
#
#   scripts/native-evidence start before --width 1200
#   tests/fixtures/artifact-card-scene.sh
#   scripts/native-evidence stop
#
# From a cagents session, give `scripts/native-evidence --remote fw16 pair` a
# steps file that runs it as `CAGENTS_EVIDENCE_TASK=$task
# "$tool/tests/fixtures/artifact-card-scene.sh"`.
#
# The conversation's one turn really runs `cagents artifact show` on a report
# written into the fixture's project, so the daemon keeps its copy, then
# replays a refused show of a Markdown file. It shoots, with the side's
# prefix as native-evidence does:
#
#   artifact-card      the page's card, with its preview where the build
#                      has the snapshot host, and the refused show's row
#   artifact-hover     the pointer on the card's Open button, its tooltip open
#   artifact-menu      the card's context menu
#   artifact-opened    after pressing Open, which the log follows with what
#                      the fixture's system opener was handed
#
# A state that does not appear within 30 seconds is logged and the scene goes
# on, so a missing state is visible in the log and the shot.
set -u
. "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
require_fixture_home CLAUDE_CONFIG_DIR "$CAGENTS_EVIDENCE_TASK/fixture/home/.claude"

here=$(cd "$(dirname "$0")" && pwd)
ne=$here/../../scripts/native-evidence
: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"
fixture=$CAGENTS_EVIDENCE_TASK/fixture
config=$fixture/home/.claude

log() { printf '== %s artifact %s\n' "$(date +%T)" "$*"; }
# The centre of the last observed text run matching the extended regular
# expression $1, as X,Y.
locate() {
    "$ne" drive observe 2>/dev/null | grep -E -- "$1" | tail -1 |
        sed -E 's/^ *\[[at][0-9]+\] +([0-9]+), +([0-9]+) +([0-9]+)x([0-9]+).*/\1 \2 \3 \4/' |
        awk '{printf "%d,%d", $1 + $3 / 2, $2 + $4 / 2}'
}
shot() {
    "$ne" drive hover 1,1 >/dev/null 2>&1
    sleep 1
    "$ne" shot "$1" >/dev/null && log "shot $1" || log "shot failed: $1"
}

mkdir -p "$config" "$fixture/home/project"
cp "$here/artifact-card-scene/report.html" "$fixture/home/project/bundle-report.html"
printf '%s\n' \
    "cagents artifact show $fixture/home/project/bundle-report.html --title 'Bundle size after the split'" \
    >"$config/fixture-run-once"
cp "$here/artifact-card-scene/tools.jsonl" "$config/fixture-tools.jsonl"
printf '%s\n' 'The split saves 212 KB on first load; the report is above.' >"$config/fixture-reply.md"
reply='212 KB|first load|report is above'
prompt='How much did splitting the bundle save?'

# A fresh fixture has no project open yet; opening one again is harmless.
"$ne" cli project open "$fixture/home/project" >/dev/null 2>&1 || log "project open failed"
sleep 2
"$ne" cli --json agent spawn --provider claude --model haiku --surface chat \
    --repository "$fixture/home/project" --prompt "$prompt" >/dev/null ||
    log "spawn failed"
opened=
for _ in $(seq 20); do
    sleep 4
    "$ne" drive hover 1,1 >/dev/null 2>&1
    sleep 1
    row=$("$ne" drive observe 2>/dev/null | grep -E 'Open channel How much' | head -1 |
        sed -E 's/^ *\[[at][0-9]+\] +([0-9]+), +([0-9]+) +([0-9]+)x([0-9]+).*/\1 \2 \3 \4/' |
        awk '{printf "%d,%d", $1 + $3 / 2, $2 + $4 / 2}')
    [ -n "$row" ] || continue
    "$ne" drive click "$row" >/dev/null 2>&1
    sleep 3
    "$ne" drive observe 2>/dev/null | grep -qE "$reply" || continue
    opened=1
    break
done
if [ -z "$opened" ]; then
    "$ne" shot artifact-did-not-open >/dev/null 2>&1
    log "the conversation did not open"
    exit 1
fi
# A card whose page is being drawn says so beneath its title until the top of
# the page shows above it; a build without the snapshot host never says it.
drawn=
for _ in $(seq 30); do
    "$ne" drive observe 2>/dev/null | grep -q 'Drawing a preview' || { drawn=1; break; }
    sleep 1
done
[ -n "$drawn" ] || log "the preview was still being drawn after 30 seconds"
# The turn's steps fold into its activity group; the card stands apart.
shot artifact-card
open=$(locate 'Open page Bundle size')
if [ -n "$open" ]; then
    "$ne" drive hover "$open" >/dev/null 2>&1
    sleep 3
    "$ne" shot artifact-hover >/dev/null && log "shot artifact-hover" || log "shot failed: artifact-hover"
    card=$(locate 'Bundle size|after the split')
    if [ -n "$card" ]; then
        "$ne" drive click --button right "$card" >/dev/null 2>&1 || log "right click failed"
        sleep 2
        "$ne" shot artifact-menu >/dev/null && log "shot artifact-menu" || log "shot failed: artifact-menu"
        "$ne" drive key Escape >/dev/null 2>&1 || :
        sleep 1
    else
        log "not found: the card's title"
    fi
    "$ne" drive click "$open" >/dev/null 2>&1 || log "click failed"
    sleep 3
    shot artifact-opened
    log "opened: $(tail -n 3 "$fixture/state/opened-urls" 2>/dev/null | tr '\n' ' ')"
else
    log "not found: the card's Open button"
fi
log done
