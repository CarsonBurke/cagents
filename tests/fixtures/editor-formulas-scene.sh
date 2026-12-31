#!/bin/bash
# A made-up report full of formulas, previewed in an editor pane of cagents
# and in ceditor, for native evidence of the math in a Markdown preview.
#
# Run from a checkout on the build host, with CAGENTS_EVIDENCE_TASK naming a
# scripts/native-evidence task (see "Native evidence" in docs/development.md),
# inside a ready session:
#
#   scripts/native-evidence start after --width 1500
#   CAGENTS_EVIDENCE_CEDITOR=/path/to/ceditor \
#       tests/fixtures/editor-formulas-scene.sh
#   scripts/native-evidence stop
#
# From a cagents session, give `scripts/native-evidence --remote fw16 pair` a
# steps file that runs it as `CAGENTS_EVIDENCE_TASK=$task
# "$tool/tests/fixtures/editor-formulas-scene.sh"`. CAGENTS_EVIDENCE_CEDITOR is
# the side's ceditor, which native-evidence doesn't build; without it the scene
# stops after the pane.
#
# The scene commits report.md to the fixture's project. The conversation's
# turns run `cagents pane open` for report.md and long.md. It shoots, with the side's prefix as
# native-evidence does:
#
#   formulas-pane      the report previewed in an editor pane
#   formulas-ceditor   the same file previewed in ceditor
#   formulas-kinds     in ceditor, display math in a paragraph, a list and a
#                      quote, a heading, a table, prices, a shell variable,
#                      and a formula that can't be drawn
#   formulas-long      the pane on a file of 600 formulas, scrolled to its end
#
# With `--ui-trace`, logs/ui-SIDE.log between the times the scene prints for
# the long file compares opening and scrolling it.
set -u
. "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
require_fixture_home CLAUDE_CONFIG_DIR "$CAGENTS_EVIDENCE_TASK/fixture/home/.claude"

here=$(cd "$(dirname "$0")" && pwd)
ne=$here/../../scripts/native-evidence
: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"
fixture=$CAGENTS_EVIDENCE_TASK/fixture
config=$fixture/home/.claude
project=$fixture/home/project

log() { printf '== %s formulas %s\n' "$(date +%T)" "$*"; }
shot() {
    "$ne" drive hover 1,1 >/dev/null 2>&1
    sleep 1
    "$ne" shot "$1" >/dev/null && log "shot $1" || log "shot failed: $1"
}
# The middle of the last thing on screen whose name matches $1, as X,Y.
place() {
    "$ne" drive observe 2>/dev/null | grep -E "$1" | tail -1 |
        sed -E 's/^ *\[[at][0-9]+\] +([0-9]+), +([0-9]+) +([0-9]+)x([0-9]+).*/\1 \2 \3 \4/' |
        awk '{printf "%d,%d", $1 + $3 / 2, $2 + $4 / 2}'
}
# Clicks what matches $1 once it shows, within 30 seconds.
click() {
    local at
    for _ in $(seq 15); do
        at=$(place "$1")
        if [ -n "$at" ]; then
            "$ne" drive click "$at" >/dev/null 2>&1
            sleep 2
            return 0
        fi
        sleep 2
    done
    log "nothing matched $1 within 30 seconds"
    return 1
}

mkdir -p "$config" "$project"
cat >"$project/report.md" <<'REPORT'
# Notes on the step size

1. **Result for $T\to\infty$:** with shrinkage ($r = \sigma_{\text{err}}/\sigma_Q$), $\mathbb{E}[1/P\mid \hat P=p] \sim 1/(\rho^2 p)$ keeps a $1/p$ pole.
2. **Why fixed $T$ fails:** via `ratio` $= G(1/2)/G(1)$, the number $\kappa_{\text{step}} = \frac{2\,\text{ratio}-1}{2\,\text{ratio}-0.5}$ gives `8M` ($0.398 \to +8.1\%$).
3. **Kernel (`Name`):**
   - Mapping `rank`'s value $p$ to $z = \mathrm{clamp}(\Phi^{-1}(1-p), -4, 4)$ fixes it.
     - Lower tail: $\lambda_- = \max(\sqrt{\varepsilon/2},\; 0.65\,\kappa_{\text{step}})$
REPORT
cat >"$project/kinds.md" <<'KINDS'
## Rate $\eta$ over time

The rate falls as \(\eta_t = \eta_0 / \sqrt{t}\), so the total is
$$
\sum_{t=1}^{T} \eta_t \approx 2 \eta_0 \sqrt{T}
$$
and the last step is small.

- In a list:
  \[ \int_0^1 x^2 \, dx = \frac{1}{3} \]

> Quoted: $a^2 + b^2 = c^2$

| Name | Value |
|---|---|
| Mean | $\mu = \frac{1}{n} \sum_i x_i$ |
| Spread | $\sigma$ |

It costs $5 to $10, with `$HOME` and $PATH:$HOME as written.

This one can't be drawn: $\notacommand{x}$, and this one can: $y^2$.
KINDS
for round in $(seq 200); do
    printf 'Step %d: $\\mathbb{E}[r_{%d}]$ where $a_t \\sim \\pi_\\Phi(\\mathcal{H}_{1:t}) + %d$, and $\\frac{n(n+1)}{%d}$ grows.\n\n' \
        "$round" "$round" "$round" "$round"
done >"$project/long.md"
git -C "$project" add report.md kinds.md long.md >/dev/null 2>&1
git -C "$project" -c user.name=Fixture -c user.email=fixture@example.invalid \
    commit --quiet -m 'Add the notes' >/dev/null 2>&1 || log "the notes were already committed"

printf '%s\n' 'cagents pane open report.md' >"$config/fixture-run-once"
# The second question waits for the first turn to end.
printf '%s\n' 2 >"$config/fixture-first-turn-seconds"
printf '%s\n' 'The notes are beside us.' >"$config/fixture-reply.md"

# A fresh fixture has no project open yet; opening one again is harmless.
"$ne" cli project open "$project" >/dev/null 2>&1 || log "project open failed"
sleep 2
"$ne" cli --json agent spawn --provider claude --model haiku --surface chat \
    --repository "$project" --prompt 'Where are the notes?' >/dev/null || log "spawn failed"
for _ in $(seq 20); do
    sleep 4
    click 'Open channel Where are' || continue
    "$ne" drive observe 2>/dev/null | grep -q 'notes are beside' && break
done
for _ in $(seq 30); do
    "$ne" drive observe 2>/dev/null | grep -q 'report.md' && break
    sleep 1
done
click 'Preview file' && sleep 2
shot formulas-pane

printf '%s\n' 'cagents pane open long.md' >"$config/fixture-run-once"
"$ne" drive click Message --settle 1 >/dev/null 2>&1
"$ne" drive type 'And the long ones?' >/dev/null 2>&1
"$ne" drive key Return >/dev/null 2>&1
for _ in $(seq 30); do
    "$ne" drive observe 2>/dev/null | grep -q 'long.md' && break
    sleep 1
done
# A pane opens behind the one being read.
click 'long\.md'
sleep 6
log 'opening the long preview'
click 'Preview file'
sleep 6
log 'scrolling the long preview'
for _ in $(seq 20); do
    "$ne" drive scroll v 15 --at 1100,500 --settle 0 >/dev/null 2>&1
done
log 'scrolled the long preview'
sleep 6
shot formulas-long

ceditor=${CAGENTS_EVIDENCE_CEDITOR:-}
[ -n "$ceditor" ] || { log 'no ceditor was named'; exit 0; }
preview() {
    "$ne" nested "$ceditor" --new-instance "$project/$1" >"$CAGENTS_EVIDENCE_TASK/logs/$2.log" 2>&1 &
    editor=$!
    sleep 8
    "$ne" nested niri msg action fullscreen-window >/dev/null 2>&1 || log 'could not fill the screen'
    sleep 2
    click 'Preview file' && sleep 2
    shot "$2"
    "$ne" nested niri msg action close-window >/dev/null 2>&1
    sleep 2
    kill "$editor" 2>/dev/null
}
preview report.md formulas-ceditor
preview kinds.md formulas-kinds
log done
