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
#   failed-again     the same once Try again was pressed, where offered
#   failed-signed-out, failed-limit
#                    a reply that failed before it began, for each reason
#   failed-light     the service's refusal in the light theme
#   failed-narrow    the same in half a window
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

# open NAME: shows the channel, once its turn has named it.
open() {
    evidence drive wait "Open channel $1" --timeout 60 >/dev/null
    evidence drive click "Open channel $1" >/dev/null
    sleep 8
}

send() {
    evidence drive click Message --settle 1 >/dev/null
    evidence drive type "$1" >/dev/null
    sleep 1
    evidence drive key Return >/dev/null
    sleep 8
}

window_open() {
    evidence drive observe 2>/dev/null | grep -q '^window dev\.cagents'
}

# The app reads its theme only at startup, and relaunch refuses while its
# window is open.
relaunch_light() {
    evidence nested niri msg action close-window >/dev/null
    for _ in $(seq 15); do
        window_open || break
        sleep 2
    done
    evidence env sh -c 'set -e
        settings=$XDG_CONFIG_HOME/cagents-development/settings.toml
        mkdir -p "${settings%/*}"
        touch "$settings"
        sed -i "/^app_theme *=/d" "$settings"
        printf "app_theme = \"light\"\n%s\n" "$(cat "$settings")" >"$settings"'
    sleep 2
    evidence relaunch >"$CAGENTS_EVIDENCE_TASK/relaunch-light.log" 2>&1 &
    for _ in $(seq 60); do
        sleep 2
        if window_open; then
            sleep 5
            return 0
        fi
    done
    printf '%s\n' 'failed-turn-scene: the app did not relaunch' >&2
    return 1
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
open 'Skip repeated rows'
shot failed-blocked
if evidence drive click Details --settle 1 >/dev/null 2>&1; then
    shot failed-details
    evidence drive click Details --settle 1 >/dev/null 2>&1 || :
fi
turn 'Skip repeated rows'
send 'Go on.'
shot failed-later

turn 'Report bad rows' 'Unhandled frame 0x1f in decoder'
spawn 'Report the rows the importer rejects.'
open 'Report bad rows'
shot failed-unknown
turn 'Report bad rows'
if evidence drive click 'Try again' --settle 1 >/dev/null 2>&1; then
    sleep 8
    shot failed-again
fi

# Started while the account still answers, and shown last.
turn 'Sort imported rows' 'stream disconnected before completion: Request blocked.'
spawn 'Sort the imported rows by date.'
evidence drive wait 'Open channel Sort imported rows' --timeout 60 >/dev/null
sleep 5

touch "$fx/home/.codex/fixture-signed-out"
open 'Skip repeated rows'
send 'Now skip empty rows too.'
shot failed-signed-out
rm "$fx/home/.codex/fixture-signed-out"

now=$(date +%s)
printf '{"ordinaryUsageAllowed":false,"rateLimits":{"limitId":"codex","planType":"plus","primary":{"usedPercent":100,"windowDurationMins":300,"resetsAt":%s},"secondary":{"usedPercent":40,"windowDurationMins":10080,"resetsAt":%s}}}\n' \
    "$((now + 7200))" "$((now + 432000))" >"$fx/home/.codex/fixture-rate-limits.json"
touch "$fx/home/.codex/fixture-enforce-usage"
open 'Report bad rows'
send 'Count them by file.'
shot failed-limit

relaunch_light
open 'Sort imported rows'
shot failed-light
evidence drive key ctrl+t >/dev/null
sleep 2
evidence drive key alt+w >/dev/null
sleep 2
shot failed-narrow
