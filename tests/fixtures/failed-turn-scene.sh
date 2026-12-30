#!/bin/bash
# A long Codex turn that changed files, lost its connection and then failed,
# for native evidence of how a chat says so. Offline: codex-tool-rows.py plays
# fixture-turn.json, and no account or model is contacted.
#
# Run it from a native-evidence steps file, as reboot-scene.sh is (see
# docs/fixtures.md), with --codex tool-rows.
#
# The turn runs more steps than a chat loads at first, so the message it
# answers isn't among them. Shots:
#
#   failed-blocked   the service blocked every request, the turn's end
#   failed-details   the same with the failure's details open, where offered
#   failed-later     once another message was answered
#   failed-unknown   a turn that ended on an error nothing here knows
set -euo pipefail
trap 'echo "failed-turn-scene: line $LINENO failed" >&2' ERR
here=$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")
. "$here/lib/fixture-home.sh"
evidence() { "${CAGENTS_EVIDENCE_TOOL:-$here/../../scripts/native-evidence}" --task "$CAGENTS_EVIDENCE_TASK" "$@"; }
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
fx=$CAGENTS_EVIDENCE_TASK/fixture
require_fixture_home CODEX_HOME "$fx/home/.codex"
project=$fx/home/project

# turn NAME [FAILURE]: what the next prompt plays.
turn() {
    python3 -I - "$fx/home/.codex/fixture-turn.json" "$@" <<'PY'
import json, os, sys
path, name, *failure = sys.argv[1:]
items = []
if failure:
    items = [{"id": f"read-{at}", "type": "commandExecution", "status": "completed",
              "command": f"sed -n 1,80p src/import/part_{at}.rs", "cwd": "/project",
              "commandActions": [], "aggregatedOutput": "", "exitCode": 0, "durationMs": 40}
             for at in range(150)]
    items += [{"id": f"edit-{at}", "type": "fileChange", "status": "completed", "changes": [
        {"path": f"src/import/{part}.rs", "kind": {"type": "update", "move_path": None},
         "diff": "@@ -1,3 +1,4 @@\n use crate::rows::Row;\n-let rows = read(path)?;\n+let rows = read(path)?;\n+let rows = dedupe(rows);\n Ok(rows)\n"}]}
        for at, part in enumerate(["reader", "rows", "dedupe", "report", "errors", "tests"])]
script = {"name": name, "answer": "The importer skips repeated rows now.", "items": items}
if failure:
    script["failure"] = {"message": failure[0], "retries": 5}
with open(path + ".next", "w") as out:
    json.dump(script, out)
os.replace(path + ".next", path)
PY
}

spawn() {
    evidence cli --json agent spawn --provider codex --surface chat \
        --repository "$project" --prompt "$1" >/dev/null
}

shot() {
    evidence drive hover 1,1 >/dev/null
    sleep 2
    evidence shot "$1"
}

touch "$fx/home/.codex/fixture-user-items"
evidence cli project open "$project" >/dev/null
turn 'Skip repeated rows' 'stream disconnected before completion: Request blocked.'
spawn 'Make the importer skip repeated rows.'
evidence drive wait 'Open channel Skip repeated rows' --timeout 60 >/dev/null
evidence drive click 'Open channel Skip repeated rows' >/dev/null
sleep 8
shot failed-blocked
if evidence drive click Details --settle 1 >/dev/null 2>&1; then
    shot failed-details
    evidence drive click Details --settle 1 >/dev/null 2>&1 || :
fi
turn 'Skip repeated rows'
evidence drive click Message --settle 1 >/dev/null
evidence drive type 'Go on.' >/dev/null
sleep 1
evidence drive key Return >/dev/null
sleep 8
shot failed-later

turn 'Report bad rows' 'Unhandled frame 0x1f in decoder'
spawn 'Report the rows the importer rejects.'
evidence drive wait 'Open channel Report bad rows' --timeout 60 >/dev/null
evidence drive click 'Open channel Report bad rows' >/dev/null
sleep 8
shot failed-unknown
