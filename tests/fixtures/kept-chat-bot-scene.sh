#!/bin/bash
# A bot that goes on in the same chat and that a script starts three times:
# "Release check" of the fixture's project is told of 1.4.0, then of 1.4.1, and
# runs once more by hand. No live provider, account or model is contacted, and
# the releases are invented.
#
# Run in a session, from a steps file or a shell on the build host, with
# CAGENTS_EVIDENCE_TASK naming a scripts/native-evidence task (see "Native
# evidence" in docs/development.md):
#
#   scripts/native-evidence start after
#   tests/fixtures/kept-chat-bot-scene.sh
#   scripts/native-evidence shot kept-chat
#   scripts/native-evidence stop
#
# It returns once the three runs are done, and prints each message that the
# agent was sent, which it also leaves in fixture/kept-chat-bot-sent.txt. The
# bot's chat then has its row in the sidebar.
set -euo pipefail
. "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
require_fixture_home CLAUDE_CONFIG_DIR "$CAGENTS_EVIDENCE_TASK/fixture/home/.claude"

here=$(cd -- "$(dirname -- "$0")/../.." && pwd)
evidence() { "${CAGENTS_EVIDENCE_TOOL:-$here/scripts/native-evidence}" "$@"; }
fixture=$CAGENTS_EVIDENCE_TASK/fixture
project=$fixture/home/project
config=$fixture/home/.claude
definition=$fixture/kept-chat-bot.json
sent=$fixture/kept-chat-bot-sent.txt
require_fixture_home CLAUDE_CONFIG_DIR "$config/fixture-reply.md"
require_fixture_home HOME "$definition"

mkdir -p "$config"
trap 'rm -f -- "$definition"' EXIT
echo 'Every download is there, and the notes say what changed.' >"$config/fixture-reply.md"
echo 0 >"$config/fixture-turn-seconds"
jq -n --arg project "$project" '{
    name: "Release check",
    prompt: "A release was just published. Check that it is whole:\n\n1. Every platform has its download, and each checksum matches its file.\n2. The release notes name what changed since the release before it, in plain words.\n3. The website offers the new version, and its download links work.\n\nFix nothing yourself. Say what is missing and where, or that all is there.",
    agent: {
        provider: "Claude",
        account: null,
        target: {repository: $project, directory: $project, channel: null},
        surface: "Chat",
        model: null,
        permission_mode: null,
        reasoning_effort: null
    },
    external: {label: "Releases"},
    session_mode: "reuse",
    visibility: "headfull",
    precheck: null
}' >"$definition"

ended() { # firing
    local state=
    for _ in $(seq 60); do
        state=$(evidence cli --json automation run "$1" |
            jq -r '.data.run.run.state // .data.run.firing.state | ascii_downcase')
        case $state in
            succeeded) return ;;
            failed | cancelled | interrupted | skipped) break ;;
        esac
        sleep 1
    done
    echo "kept-chat-bot-scene: a run is ${state:-unknown}, not done" >&2
    exit 1
}

evidence cli project open "$project" >/dev/null
read -r bot revision < <(
    evidence cli --json automation create --definition "$definition" |
        jq -er '.data.automation | "\(.id) \(.revision)"'
)
execution=$(evidence cli --json automation enable "$bot" --revision "$revision" --confirm |
    jq -er '.data.automation.execution_revision')
for version in 1.4.0 1.4.1; do
    ended "$(evidence cli --json bot trigger "$bot" --source "GitHub" \
        --input "Release $version is out" | jq -er '.data.firing.id')"
    # The provider lets go of the run a moment after its last word.
    sleep 3
done
ended "$(evidence cli --json automation run-now "$bot" --execution-revision "$execution" \
    --request-id "$(cat /proc/sys/kernel/random/uuid)" --confirm | jq -er '.data.firing.id')"

evidence cli --json automation history "$bot" | jq -er '[.data | .. | objects | .agent? | strings] | unique | length == 1' >/dev/null || {
    echo "kept-chat-bot-scene: the runs were not in one chat" >&2
    exit 1
}
jq -r 'select(.type == "user") | .message.content
    | if type == "string" then . else map(.text? // empty) | join("") end
    | select(. != "") | "── sent ──\n\(.)\n"' "$config"/projects/*/*.jsonl | tee "$sent"
