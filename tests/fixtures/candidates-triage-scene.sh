#!/bin/bash
# The Candidates list of a person running many agents, for native evidence of
# its rows, filters and selection: three projects whose branches are partly
# filed, partly nobody's, partly pull requests in every state and partly weeks
# old, with agents at work on some. See tests/fixtures/candidates-triage.py for
# the data.
#
# Run in a session, from a steps file or a shell on the build host, with
# CAGENTS_EVIDENCE_TASK naming a scripts/native-evidence task (see "Native
# evidence" in docs/development.md):
#
#   scripts/native-evidence start after --width 1500
#   tests/fixtures/candidates-triage-scene.sh live [--leftovers N] [--more N]   # each session
#   tests/fixtures/candidates-triage-scene.sh open    # opens the list
#
# `live` makes the projects and seeds the forge (once per fixture), opens the
# projects, then starts synthetic Claude agents
# (tests/fixtures/chat-composer-claude.sh): one working on atlas's
# fix/seam-rounding, which nobody filed, one asking for permission on atlas's
# pull request #48, one working on a candidate filed in comet, and one asking a
# question in comet's idea/ranking-notes, where there is no work yet. A stopped
# session keeps no running agent, so it runs in every session.
#
# `open` opens the list with its shortcut and waits for its rows.
set -euo pipefail

here=$(cd -- "$(dirname -- "$0")/../.." && pwd)
evidence() { "${CAGENTS_EVIDENCE_TOOL:-$here/scripts/native-evidence}" "$@"; }
: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"
fixture=$CAGENTS_EVIDENCE_TASK/fixture
frames=$fixture/home/.claude/fixture-frames.jsonl
turns=$fixture/home/.claude/fixture-turns.jsonl
. "$here/tests/fixtures/lib/fixture-home.sh"
require_fixture_home CLAUDE_CONFIG_DIR "$frames"
require_fixture_home CLAUDE_CONFIG_DIR "$turns"
. "$here/tests/fixtures/lib/scene-agents.sh"

cmd_live() {
    local project
    evidence env sh -c 'exec python3 -I "$0" --cagents "$CARGO_TARGET_DIR/dev-runtime/cagents" "$@"' \
        "$here/tests/fixtures/candidates-triage.py" "$@" >/dev/null
    for project in atlas beacon comet; do
        evidence cli project open "$fixture/triage/$project" >/dev/null
    done
    agent working "$fixture/triage/atlas/.worktrees/fix-seam-rounding"
    agent permission "$fixture/triage/atlas/.worktrees/feat-vector-tiles"
    agent working "$fixture/triage/comet/.worktrees/cache-facet-counts-per-query"
    agent question "$fixture/triage/comet/.worktrees/idea-ranking-notes"
    rm -f -- "$frames"
}

cmd_open() {
    evidence drive key ctrl+shift+k >/dev/null
    evidence drive wait 'Serve vector tiles beside raster ones' --timeout 60 >/dev/null
    # The first scan reads every checkout and asks the forge.
    sleep 8
}

case ${1:-} in
    live) shift; cmd_live "$@" ;;
    open) cmd_open ;;
    *) sed -n '2,24p' "$0" >&2; exit 2 ;;
esac
