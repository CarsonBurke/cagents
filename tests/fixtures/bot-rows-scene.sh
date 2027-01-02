#!/bin/bash
# Three bots of the fixture's project whose sidebar rows each say something
# else. No live provider, account or model is contacted, and what the bots do is
# invented.
#
#   Release watch     its chat left a command running, and its next run waits
#                     for that, since a person allowed the chat something that
#                     lasts as long as its process
#   Nightly review    its run asks a question (waiting-automation-scene.sh)
#   Dependency check  its run waits for an agent slot, of which the scene
#                     leaves none
#
# Run in a session, from a steps file or a shell on the build host, with
# CAGENTS_EVIDENCE_TASK naming a scripts/native-evidence task (see "Native
# evidence" in docs/development.md):
#
#   scripts/native-evidence start after
#   tests/fixtures/bot-rows-scene.sh
#   scripts/native-evidence shot bot-rows
#   scripts/native-evidence stop
#
# It returns once the daemon says each run is as above, whether or not the
# window shows that. Shoot within a minute: the daemon then tries the runs that
# wait again, and "Release watch" may come to wait for a slot too.
set -euo pipefail
here=$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")
. "$here/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
require_fixture_home CLAUDE_CONFIG_DIR "$CAGENTS_EVIDENCE_TASK/fixture/home/.claude"

evidence() { "${CAGENTS_EVIDENCE_TOOL:-$here/../../scripts/native-evidence}" "$@"; }
fixture=$CAGENTS_EVIDENCE_TASK/fixture
project=$fixture/home/project
frames=$fixture/home/.claude/fixture-frames.jsonl
definition=$fixture/bot-rows.json
limit=$fixture/config/cagents-development/agent-concurrency.toml
require_fixture_home CLAUDE_CONFIG_DIR "$frames"
require_fixture_home HOME "$definition"
require_fixture_home HOME "$limit"

bot() { # name, prompt: prints its ID and the revision to run
    jq -n --arg project "$project" --arg name "$1" --arg prompt "$2" '{
        name: $name,
        prompt: $prompt,
        agent: {
            provider: "Claude",
            account: null,
            target: {repository: $project, directory: $project, channel: null},
            surface: "Chat",
            model: null,
            permission_mode: null,
            reasoning_effort: null
        },
        schedule: {pattern: {daily: {hour: 9, minute: 0}}, timezone: "UTC"},
        session_mode: "reuse",
        precheck: null
    }' >"$definition"
    local id revision
    read -r id revision < <(
        evidence cli --json automation create --definition "$definition" |
            jq -er '.data.automation | "\(.id) \(.revision)"'
    )
    evidence cli --json automation enable "$id" --revision "$revision" --confirm |
        jq -er '.data.automation | "\(.id) \(.execution_revision)"'
}
run() { # bot ID, execution revision: prints its run's ID
    evidence cli --json automation run-now "$1" --execution-revision "$2" \
        --request-id "$(cat /proc/sys/kernel/random/uuid)" --confirm | jq -er '.data.firing.id'
}
until_run() { # run ID, what to say of it, jq filter that holds once it is so
    local run=
    for _ in $(seq 60); do
        run=$(evidence cli --json automation run "$1" | jq -c .data.run)
        ! jq -e "$3" <<<"$run" >/dev/null || return 0
        sleep 1
    done
    echo "bot-rows-scene: $2 isn't so: $run" >&2
    exit 1
}

mkdir -p "${frames%/*}" "${limit%/*}"
trap 'rm -f -- "$definition" "$frames"' EXIT
evidence cli project open "$project" >/dev/null

sed 's/Build the workspace/Wait for 200 machines on 1.4.0/g; s/cargo build --workspace/scripts\/wait-for-machines 200/
     s/The retry limits are right\. .* when it finishes\./So far 41 machines have 1.4.0. I will check again once there are 200./' \
    "$here/waiting-agent-scene/command-launch.jsonl" >"$frames"
read -r watch revision < <(bot "Release watch" "See how many machines have the release.")
first=$(run "$watch" "$revision")
until_run "$first" "the first run ended" '(.run.state // .firing.state) | ascii_downcase == "succeeded"'
rm -f -- "$frames"
evidence drive click 'Release watch' >/dev/null
evidence drive wait 'So far 41 machines' --timeout 30 >/dev/null
jq -cn '
    {type:"control_request",request_id:"request-@TURN@",request:{subtype:"can_use_tool",
     tool_name:"Bash",tool_use_id:"tool-@TURN@",input:{command:"scripts/machines --older-than 1.4.0"},
     permission_suggestions:[{type:"addRules",behavior:"allow",destination:"localSettings",
        rules:[{toolName:"Bash",ruleContent:"scripts/machines:*"}]}]}},
    {"_answered":true},
    {type:"assistant",uuid:"said-@TURN@",message:{id:"said-@TURN@",role:"assistant",
     content:[{type:"text",text:"Most of them are in the east region."}]}}' >"$frames"
evidence drive type 'Which machines are still behind?' >/dev/null
evidence drive key Return >/dev/null
evidence drive wait 'Other ways to allow' --timeout 30 >/dev/null
evidence drive click 'Other ways to allow' >/dev/null
evidence drive wait 'Allow in this chat' --timeout 15 >/dev/null
evidence drive click 'Allow in this chat' >/dev/null
evidence drive wait 'Most of them are in the east region.' --timeout 30 >/dev/null
rm -f -- "$frames"
until_run "$(run "$watch" "$revision")" "the next run waits" \
    '.firing.diagnostic // "" | test("its chat is still (busy|running a command)")'

"$here/waiting-automation-scene.sh"

echo 'total = 1' >"$limit"
read -r check revision < <(bot "Dependency check" "List the dependencies that have a fix.")
until_run "$(run "$check" "$revision")" "the run waits for a slot" \
    '.firing.diagnostic // "" | startswith("Waiting for an agent slot")'
