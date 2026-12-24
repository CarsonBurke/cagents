#!/bin/bash
# Native evidence for a scheduled run that was missed, as when the computer
# slept through it, using only the offline Codex `tool-rows` peer.
#
# Start with --codex tool-rows --portal gtk. A pair steps file can run
#   CAGENTS_EVIDENCE_TASK=$task "$tool/tests/fixtures/automation-missed-scene.sh"
#
# A daily automation's next run is set back two hours, twice. Shoots:
#
#   missed   the automation's page, and the notification, where there is one.
#
# Then prints every notification sent: at most one, for both missed runs.
set -euo pipefail
here=$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")
. "$here/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"
ne=${CAGENTS_EVIDENCE_COMMAND:-$here/../../scripts/native-evidence}
project=$CAGENTS_EVIDENCE_TASK/fixture/home/project
notes=$CAGENTS_EVIDENCE_TASK/scene-${SIDE:-side}-automation-missed
require_fixture_home CAGENTS_EVIDENCE_NOTES "$notes"
mkdir -p "$notes"

skipped() { # how many missed runs the history has, several of them in one row
    "$ne" cli --json automation history |
        jq '[.data | .. | objects | select(.skip? == "missed_deadline")
            | .skipped_occurrences.count // 1] | add // 0'
}
miss() { # automation ID, N: its next run was due N minutes later than two hours ago
    local before until=$((SECONDS + 90))
    before=$(skipped)
    "$ne" env python3 -I -c '
import json, os, pathlib, sqlite3, sys, time
model = next(pathlib.Path(os.environ["XDG_DATA_HOME"]).rglob("workspace-model.sqlite3"))
due = int(time.time()) // 60 * 60 - 7200 + int(sys.argv[2]) * 60
with sqlite3.connect(model, timeout=30) as db:
    record, = db.execute("SELECT record FROM automations WHERE id = ?", (sys.argv[1],)).fetchone()
    record = json.loads(record)
    record["next"] = {"due_ms": due * 1000, "local": time.strftime("%Y-%m-%dT%H:%M", time.gmtime(due))}
    db.execute("UPDATE automations SET record = ?, next_due_ms = ? WHERE id = ?",
               (json.dumps(record), due * 1000, sys.argv[1]))
' "$1" "$2"
    # The scheduler looks at the clock once a minute.
    while [ "$(skipped)" -le "$before" ]; do
        [ "$SECONDS" -lt "$until" ] || { echo "the missed run was not recorded" >&2; exit 1; }
        sleep 2
    done
}

# The app reads whether to notify while it is focused, and whether the text is
# shown, as it starts.
width=$("$ne" drive --json observe | jq .output.logical.width)
"$ne" drive click "$((width - 33)),21" >/dev/null
"$ne" drive wait --gone Projects >/dev/null
"$ne" env sh -c 'f="$CAGENTS_EVIDENCE_FIXTURE/config/cagents-development/settings.toml"
    sed -i "/^while_focused *=/d; /^message_previews *=/d" "$f"
    if grep -q "^\[notifications\]" "$f"; then
        sed -i "/^\[notifications\]/a while_focused = true\nmessage_previews = true" "$f"
    else printf "\n[notifications]\nwhile_focused = true\nmessage_previews = true\n" >>"$f"; fi'
"$ne" relaunch &
"$ne" drive wait Projects --timeout 60 >/dev/null

"$ne" cli project open "$project" >/dev/null
jq -n --arg project "$project" '{
    name: "Nightly review",
    prompt: "Review what merged today.",
    agent: {
        provider: "Codex", account: null,
        target: {repository: $project, directory: $project, channel: null},
        surface: "Chat", model: null, permission_mode: null, reasoning_effort: null
    },
    schedule: {pattern: {daily: {hour: 9, minute: 0}}, timezone: "UTC"},
    session_mode: "fresh",
    precheck: null
}' >"$notes/definition.json"
automation=$("$ne" cli --json automation create --definition "$notes/definition.json" | jq -c .data.automation)
id=$(jq -r .id <<<"$automation")
"$ne" cli automation enable "$id" --revision "$(jq -r .revision <<<"$automation")" --confirm \
    >"$notes/enable.txt" 2>&1 || { cat "$notes/enable.txt" >&2; exit 1; }
"$ne" drive click Automations >/dev/null
"$ne" drive wait 'Nightly review' --timeout 30 >/dev/null
"$ne" drive click 'Select automation Nightly review' >/dev/null
miss "$id" 0
# The notice may go out with the scheduler's next look.
if "$ne" notification wait --timeout 75 >"$notes/notification.txt" 2>&1; then
    "$ne" shot automation-missed --notification
else
    "$ne" shot automation-missed
fi
miss "$id" 1
sleep 65
"$ne" notification list >&2 || :
"$ne" drive observe >"$notes/missed.txt" 2>&1 || :
