#!/bin/bash
# An automation that keeps its runs in the background, with one run that waits
# for the person: "Nightly review" of the fixture's project asks a question.
# No live provider, account or model is contacted, and the question is
# invented.
#
# Run in a session, from a steps file or a shell on the build host, with
# CAGENTS_EVIDENCE_TASK naming a scripts/native-evidence task (see "Native
# evidence" in docs/development.md):
#
#   scripts/native-evidence start after
#   tests/fixtures/waiting-automation-scene.sh
#   scripts/native-evidence shot waiting-run
#   scripts/native-evidence stop
#
# It returns once the daemon says the run waits, whether or not the window
# shows that. Answering the question ends the run.
set -euo pipefail
. "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
require_fixture_home CLAUDE_CONFIG_DIR "$CAGENTS_EVIDENCE_TASK/fixture/home/.claude"

here=$(cd -- "$(dirname -- "$0")/../.." && pwd)
evidence() { "${CAGENTS_EVIDENCE_TOOL:-$here/scripts/native-evidence}" "$@"; }
fixture=$CAGENTS_EVIDENCE_TASK/fixture
project=$fixture/home/project
frames=$fixture/home/.claude/fixture-frames.jsonl
definition=$fixture/waiting-automation.json
require_fixture_home CLAUDE_CONFIG_DIR "$frames"
require_fixture_home HOME "$definition"

mkdir -p "${frames%/*}"
# The turn takes its frames as it starts, so they are gone before another chat
# could play them.
trap 'rm -f -- "$frames" "$definition"' EXIT
jq -cn '
    {type:"assistant",uuid:"said-@TURN@",message:{id:"said-@TURN@",role:"assistant",
     content:[{type:"text",text:"Two of yesterday'"'"'s changes touch the same limit."}]}},
    {type:"control_request",request_id:"request-@TURN@",request:{subtype:"can_use_tool",
     tool_name:"AskUserQuestion",tool_use_id:"tool-@TURN@",input:{questions:[{
        question:"Which limit should the release notes give?",header:"Limit",multiSelect:false,
        options:[{label:"50 requests",description:"The one in the settings"},
                 {label:"60 requests",description:"The one in the last change"}]}]}}},
    {"_answered":true}' >"$frames"
jq -n --arg project "$project" '{
    name: "Nightly review",
    prompt: "Review the day'"'"'s changes and draft the release notes.",
    agent: {
        provider: "Claude",
        account: null,
        target: {repository: $project, directory: $project, channel: null},
        surface: "Chat",
        model: null,
        permission_mode: null,
        reasoning_effort: null
    },
    schedule: {pattern: {daily: {hour: 2, minute: 0}}, timezone: "UTC"},
    session_mode: "fresh",
    precheck: null,
    visibility: "headless"
}' >"$definition"

evidence cli project open "$project" >/dev/null
read -r automation revision < <(
    evidence cli --json automation create --definition "$definition" |
        jq -er '.data.automation | "\(.id) \(.execution_revision)"'
)
firing=$(evidence cli --json automation run-now "$automation" --execution-revision "$revision" \
    --request-id "$(cat /proc/sys/kernel/random/uuid)" --confirm | jq -er '.data.firing.id')
state=
for _ in $(seq 60); do
    state=$(evidence cli --json automation run "$firing" |
        jq -r '.data.run.run.state // .data.run.firing.state | ascii_downcase')
    [ "$state" != waiting ] || exit 0
    sleep 1
done
echo "waiting-automation-scene: the run is ${state:-unknown}, not waiting" >&2
exit 1
