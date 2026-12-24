#!/bin/bash
# The steward queue at work, for native evidence: an automation of the
# person's own takes items from it two at a time, in the projects that
# candidates-triage-scene.sh makes.
#
# Run in a session, from a steps file or a shell on the build host, with
# CAGENTS_EVIDENCE_TASK naming a scripts/native-evidence task (see "Native
# evidence" in docs/development.md), once `candidates-triage-scene.sh live` ran:
#
#   tests/fixtures/steward-queue-scene.sh automation   # one that takes the queue
#   tests/fixtures/steward-queue-scene.sh queue        # marks work in every state
#   tests/fixtures/steward-queue-scene.sh check COUNT  # after a restart, say
#
# `queue` marks six of atlas's branches and pull requests: one whose run
# finished, one whose run asks something, one an agent works on and three that
# wait. Its agents are synthetic (tests/fixtures/chat-composer-claude.sh).
#
# `check` fails unless COUNT runs were started, each for a different item,
# with the prompt the automation holds and nothing added to it.
set -euo pipefail

here=$(cd -- "$(dirname -- "$0")/../.." && pwd)
evidence() { "${CAGENTS_EVIDENCE_TOOL:-$here/scripts/native-evidence}" "$@"; }
: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"
fixture=$CAGENTS_EVIDENCE_TASK/fixture
frames=$fixture/home/.claude/fixture-frames.jsonl
turns=$fixture/home/.claude/fixture-turns.jsonl
atlas=$fixture/triage/atlas
. "$here/tests/fixtures/lib/fixture-home.sh"
require_fixture_home CLAUDE_CONFIG_DIR "$frames"
require_fixture_home CLAUDE_CONFIG_DIR "$turns"
. "$here/tests/fixtures/lib/scene-agents.sh"

name="Steward what I marked"
prompt="Review {branch} in {worktree} and fix what you find. Its pull request: {pull_request}.
Merge it once its checks pass, but only if this says merge: {mode}."

cmd_automation() {
    local definition=$fixture/steward-queue.json saved
    require_fixture_home HOME "$definition"
    jq -n --arg name "$name" --arg prompt "$prompt" --arg project "$atlas" '{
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
        steward_queue: {scope: "everywhere", at_once: 2},
        session_mode: "fresh",
        precheck: null
    }' >"$definition"
    saved=$(evidence cli --json automation create --definition "$definition" |
        jq -er '.data.automation | "\(.id) \(.revision)"')
    evidence cli automation enable "${saved% *}" --revision "${saved#* }" --confirm >/dev/null
}

mark() { # BRANCH [--merge]
    (cd "$atlas" && evidence cli work steward add --project "$atlas" "$@") >/dev/null
}

# taken STATE BRANCH: marks BRANCH, and returns once its run plays STATE.
taken() {
    local before
    : >>"$turns"
    before=$(opened)
    frames_for "$1"
    mark "$2" "${@:3}"
    for _ in $(seq 90); do
        [ "$(opened)" -gt "$before" ] && return
        sleep 0.5
    done
    echo "steward-queue-scene: no run took $2" >&2
    return 1
}

cmd_queue() {
    taken finished perf/label-cache-a
    taken question perf/lazy-projections
    taken working refactor/style-parser --merge
    rm -f -- "$frames"
    mark fix/geocoder-misses --merge
    mark perf/label-cache-b
    mark fix/seam-rounding
    evidence cli work steward
}

cmd_check() {
    local id runs
    id=$(evidence cli --json automation list |
        jq -er --arg name "$name" '.data.automations[] | select(.name == $name) | .id')
    runs=$(evidence cli --json automation history "$id" | jq -c '[.data.history.firings[]
        | {item: .trigger.steward_queue.item, attempt: .trigger.steward_queue.attempt, state}]')
    printf '%s\n' "$runs"
    jq -e --argjson count "$1" \
        'length == $count and ([.[].attempt] | unique | length) == $count' <<<"$runs" >/dev/null
}

case ${1:-} in
    automation) cmd_automation ;;
    queue) cmd_queue ;;
    check) cmd_check "${2:?say how many runs}" ;;
    *) sed -n '2,20p' "$0" >&2; exit 2 ;;
esac
