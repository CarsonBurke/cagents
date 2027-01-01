#!/bin/bash
# Native evidence for how the start of a chat reads that a person didn't
# start, using only the offline Claude peer. A pair steps file can run
#   CAGENTS_EVIDENCE_TASK=$task "$tool/tests/fixtures/chat-beginning-scene.sh" WIDTH
# where WIDTH is the session's --width.
#
#   agent   a chat another one started, from its first message on.
#   open    the same, with that message open.
#   top     the same once it is longer than the view, scrolled back to its top.
#   bot     a chat that is a run of an automation.
set -euo pipefail
. "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
fixture=$CAGENTS_EVIDENCE_TASK/fixture
require_fixture_home CLAUDE_CONFIG_DIR "$fixture/home/.claude"
width=${1:?usage: chat-beginning-scene.sh WIDTH}
case $width in *[!0-9]*) exit 2 ;; esac
here=$(cd "$(dirname "$0")" && pwd)
ne=${CAGENTS_EVIDENCE_COMMAND:-$here/../../scripts/native-evidence}
project=$fixture/home/project
notes=$CAGENTS_EVIDENCE_TASK/scene-${SIDE:-side}-chat-beginning
require_fixture_home CAGENTS_EVIDENCE_NOTES "$notes"
mkdir -p "$notes"

shot() {
    "$ne" drive hover 1,1 >/dev/null
    sleep 1
    "$ne" shot "beginning-$1"
    echo "== $1" >&2
    "$ne" drive observe >"$notes/$1.txt" 2>&1 || :
}
in_config() { # file, content: writes it in the fixture Claude's directory
    "$ne" env sh -c 'mkdir -p "$HOME/.claude"; printf "%s\n" "$2" >"$HOME/.claude/$1"' sh "$1" "$2"
}
# The arrow at the end of the last row that says $1, which has no label.
arrow() {
    "$ne" drive observe 2>/dev/null | python3 -I -c '
import re, sys
words, width = sys.argv[1].lower(), int(sys.argv[2])
found = []
for line in sys.stdin:
    at = re.search(r"\[t\d+\]\s+(\d+),\s+(\d+)\s+(\d+)x(\d+)", line)
    if at and int(at[1]) >= 270 and int(at[2]) > 80 and words in line.lower():
        found.append(tuple(map(int, at.groups())))
if not found:
    sys.exit(f"no row says {words}")
_, y, _, h = max(found, key=lambda row: row[1])
print(f"{260 + (width - 270) // 2 - 26},{y + h // 2}")' "$1" "$width"
}

in_config fixture-first-turn-seconds 1
in_config fixture-reply.md 'The links work, but for two that moved. I corrected both.'
"$ne" cli project open "$project" >/dev/null
channel=$("$ne" cli --json channel spawn --repository "$project" --title 'Release notes' | jq -er .data.channel.id)
parent=$("$ne" cli --json agent spawn --provider claude --model haiku --surface chat \
    --repository "$project" --channel "$channel" \
    --name tidy-release-notes \
    --prompt 'Tidy the release notes.' | jq -er .data.agent.id)
"$ne" drive wait 'Open channel Release notes' --timeout 30 >/dev/null
"$ne" drive click 'Open channel Release notes' >/dev/null
sleep 5
if "$ne" drive observe 2>/dev/null | rg -F 'Source control' >/dev/null; then
    "$ne" drive key alt+i >/dev/null
fi
in_config fixture-run-once "cagents agent spawn --name links --model haiku --surface chat 'Open every link in the release notes and correct the ones that moved.'"
"$ne" cli agent send "$parent" 'Have another agent check the links.' >/dev/null
sleep 12
"$ne" drive click "$(arrow links)" >/dev/null
sleep 4
shot agent
"$ne" drive click 'Show delivery details' >/dev/null
sleep 1
shot open
"$ne" drive click 'Hide delivery details' >/dev/null
in_config fixture-reply.md "$(for page in $(seq 1 30); do
    printf '%s\n\n' "Page $page: every link on it opens the page it names."
done)"
# The new chat is beside the one that started it.
beside=$((260 + (width - 260) * 3 / 4))
"$ne" drive click "$beside,815" >/dev/null
"$ne" drive type 'List every page you looked at.' >/dev/null
"$ne" drive key Return >/dev/null
sleep 6
"$ne" drive scroll --at "$beside,400" v -- -80 >/dev/null
sleep 2
shot top

jq -n --arg project "$project" '{
    name: "Morning review",
    prompt: "Review yesterday'"'"'s changes and name the risky ones.",
    agent: {
        provider: "Claude",
        account: null,
        target: {repository: $project, directory: $project, channel: null},
        surface: "Chat",
        model: "haiku",
        permission_mode: null,
        reasoning_effort: null
    },
    schedule: {pattern: {daily: {hour: 9, minute: 0}}, timezone: "UTC"},
    session_mode: "fresh",
    precheck: null
}' >"$notes/definition.json"
in_config fixture-reply.md 'Two changes touch the updater. Neither has a test for a full disk.'
bot=$("$ne" cli --json automation create --definition "$notes/definition.json" | jq -c .data.automation)
"$ne" cli automation run-now "$(jq -r .id <<<"$bot")" \
    --execution-revision "$(jq -r .execution_revision <<<"$bot")" \
    --request-id "$(cat /proc/sys/kernel/random/uuid)" --confirm >"$notes/run-now.txt" 2>&1 ||
    cat "$notes/run-now.txt" >&2
sleep 12
"$ne" drive click 'switch sidebar to Bots' >/dev/null
"$ne" drive wait 'Morning review' --timeout 30 >/dev/null
"$ne" drive click 'Morning review ·' >/dev/null
sleep 5
shot bot
