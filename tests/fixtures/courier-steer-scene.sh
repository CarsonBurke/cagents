#!/bin/bash
# Native evidence of how `cagents send` reaches a conversation: steered into
# the turn it is working on, or started as its next prompt. Run inside a
# native-evidence session started with --acp; no live provider, account or
# model is contacted.
#
#   scripts/native-evidence start after --acp --width 1200
#   CAGENTS_EVIDENCE_TASK=... SIDE=after tests/fixtures/courier-steer-scene.sh
#   scripts/native-evidence stop
#
# From a cagents session, give `scripts/native-evidence --remote fw16 pair
# --acp` a steps file that runs `CAGENTS_EVIDENCE_TASK=$task
# "$tool/tests/fixtures/courier-steer-scene.sh"`, with SIDE set as the pair
# sets it.
#
# In the channel "Release lead", a conversation works on a long build, in a
# turn the person started. COURIER_SCENE_LEAD picks its agent: agy (default),
# the offline ACP agent, waits ten minutes on the build in the background;
# claude, the synthetic Claude, runs it as a Bash call held until the scene
# lets it go on (pair with --acp for the senders' fixture); codex, the
# offline Codex peer, works through a ten-minute plan (pair with --codex
# tool-rows). Each sender runs this side's real `cagents send` as a Bash call of
# the synthetic Claude, and is shot with its row's tooltip:
#
#   steered   "Release notes" tells the busy lead the checks passed. Shoots
#             steered-sender, the sender's row, and steered-recipient, the
#             lead's turn, which answers a message steered into it.
#   prompted  "Changelog" asks an idle conversation the person started, which
#             no agent run takes, for its summary. Shoots prompted-sender, the
#             sender's row, and prompted-recipient, the turn the message
#             started there. (An idle agent takes a message as a run, as
#             before.)
#
#   stopped   With COURIER_SCENE_LEAD=claude, in place of steered: the
#             person stops the lead's turn while Claude Code holds the
#             message, and the stopped turn takes it in. Claude Code
#             records the stop first and answers the Stop
#             COURIER_SCENE_STOP_ANSWER_SECONDS (12 by default) later, past
#             the moment the notice waits for. Shoots stopped-working, the
#             turn before the Stop; stopped-notice, the notice shown while
#             the answer is still out; and stopped-message, the message gone
#             in above it. A reading of the transcript about every two
#             seconds, the notices and the message in order, is logged and kept in the task's
#             logs/stopped-timeline-SIDE.txt. The scene fails if a notice is
#             ever shown twice, and on the after side unless the notice
#             showed alone while the answer was out and the message ended up
#             above it.
#
# COURIER_SCENE_CASES names the cases to run, "steered prompted" by default.
# COURIER_SCENE_QUEUE_SECONDS has the synthetic Claude lead say it queued the
# steered message only that many seconds after it arrives, as a provider slow
# to acknowledge it does: past the sender's short wait, its row says the
# message was handed over and arrives at the turn's next step.
# To replay the receipt-write overlap, use a fresh native-evidence session
# with COURIER_SCENE_LEAD=claude COURIER_SCENE_CASES=steered and
# COURIER_SCENE_RECEIPT_LOCK_MS=90. Use 800 to outlast both lookups in
# the baseline build and show the patched helper's later retry. Timing is recorded in
# logs/receipt-lock-SIDE.txt.
set -euo pipefail

here=$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")
. "$here/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
evidence() { "${CAGENTS_EVIDENCE_TOOL:-$here/../../scripts/native-evidence}" "$@"; }
: "${CAGENTS_EVIDENCE_TASK:?name a ready native-evidence task}"
: "${SIDE:?set SIDE to before or after}"
fixture=$CAGENTS_EVIDENCE_TASK/fixture
config=$fixture/home/.claude
acp=$fixture/acp/agy
codex_home=$fixture/home/.codex
lead=${COURIER_SCENE_LEAD:-agy}
require_fixture_home CLAUDE_CONFIG_DIR "$config"
require_fixture_home CLAUDE_CONFIG_DIR "$config/fixture-run-once"
require_fixture_home CLAUDE_CONFIG_DIR "$config/fixture-reply.md"
require_fixture_home CLAUDE_CONFIG_DIR "$config/fixture-first-turn-seconds"
require_fixture_home 'ACP agent state' "$acp/background-seconds"
require_fixture_home CLAUDE_CONFIG_DIR "$config/fixture-frames.jsonl"
require_fixture_home CLAUDE_CONFIG_DIR "$config/fixture-release.steered"
require_fixture_home CODEX_HOME "$codex_home/fixture-turn.json"
require_fixture_home CODEX_HOME "$codex_home/fixture-plan"
case $lead in
    agy | claude | codex) ;;
    *) printf '%s\n' "courier-steer-scene: no lead agent $lead" >&2; exit 2 ;;
esac
cases=" ${COURIER_SCENE_CASES:-steered prompted} "
receipt_lock_ms=${COURIER_SCENE_RECEIPT_LOCK_MS:-}
if [ -n "$receipt_lock_ms" ] && { [ "$lead" != claude ] || [ "$cases" != ' steered ' ]; }; then
    printf '%s\n' 'courier-steer-scene: the receipt replay needs a Claude lead and only the steered case' >&2
    exit 2
fi
case $cases in
    *' stopped '*)
        [ "$lead" = claude ] || {
            printf '%s\n' 'courier-steer-scene: the stopped case needs COURIER_SCENE_LEAD=claude' >&2
            exit 2
        }
        require_fixture_home CLAUDE_CONFIG_DIR "$config/fixture-stop-takes-steers"
        require_fixture_home CLAUDE_CONFIG_DIR "$config/fixture-stop-answer-seconds"
        ;;
esac
[ -d "$fixture/bin" ] && [ -d "$fixture/home/project/.git" ] && [ -d "$config" ] || {
    printf '%s\n' 'courier-steer-scene: start native-evidence first' >&2
    exit 2
}
[ -x "$fixture/bin/agy" ] && [ -d "$acp" ] || {
    printf '%s\n' 'courier-steer-scene: start native-evidence with --acp' >&2
    exit 2
}
[ "$lead" != codex ] || [ -d "$codex_home" ] || {
    printf '%s\n' 'courier-steer-scene: start native-evidence with --codex tool-rows' >&2
    exit 2
}
# This side's own CLI: the provider's PATH need not hold the development
# build.
cli=$CAGENTS_EVIDENCE_TASK/target-$SIDE/dev-runtime/cagents
[ -x "$cli" ] || { printf '%s\n' "courier-steer-scene: no CLI at $cli" >&2; exit 2; }

# The composer, at the session's width of 1200.
composer=${COURIER_SCENE_COMPOSER:-536,814}
row=${COURIER_SCENE_ROW:-400,134}

log() { printf '== %s %s\n' "$(date +%T)" "$*" >&2; }

shot() {
    evidence drive hover 1,1 >/dev/null
    sleep 1
    evidence shot "$1"
}

# Shoot $1 with the pointer on the sender's row, once its tooltip says how
# the message arrived, as text matching $2. The row is the first under the
# sender's prompt.
row_shot() {
    local tries=0
    # The row's small status word reads unreliably, so wait on the tooltip,
    # hovering afresh until the row is there to show it.
    until {
        evidence drive hover 1,1 >/dev/null
        sleep 1
        evidence drive hover "$row" >/dev/null
        sleep 2
        visible "$2"
    }; do
        tries=$((tries + 1))
        [ "$tries" -lt 10 ] || await "$2" 0
    done
    evidence shot "$1"
}

visible() {
    evidence drive observe 2>/dev/null | grep -qE -- "$1"
}

# Wait up to $2 seconds for text matching $1. On a timeout the scene keeps
# what the window showed, then fails.
await() {
    local pattern=$1 seconds=${2:-60} waited=0
    while ! visible "$pattern"; do
        if [ "$waited" -ge "$seconds" ]; then
            log "not shown within ${seconds}s: $pattern"
            evidence drive observe >&2 || :
            evidence shot "debug-missing" >&2 || :
            exit 1
        fi
        sleep 2
        waited=$((waited + 2))
    done
}

# Wait up to $2 seconds for the session titled $1 to be idle.
await_idle() {
    local waited=0
    until evidence cli --json sessions --all |
        jq -e --arg title "$1" 'any(.. | objects | select(.title? == $title and .state? != null); .state == "idle")' >/dev/null; do
        if [ "$waited" -ge "$2" ]; then
            log "$1 is not idle within ${2}s"
            evidence cli --json sessions --all >&2 || :
            exit 1
        fi
        sleep 2
        waited=$((waited + 2))
    done
}

channel() {
    evidence cli --json channel spawn --repository "$fixture/home/project" --title "$1" |
        jq -er '.data.channel.id'
}

# The centre of the sidebar row titled $1, matched on its last word, which
# the reader keeps whole. The transcript can name the same channel, as a
# peer message's "Message from Release notes" does, so only the sidebar's
# runs count.
sidebar_row() {
    evidence drive --json observe 2>/dev/null | /usr/bin/python3 -c '
import json, sys
word = sys.argv[1].split()[-1].lower()
runs = [r for r in json.load(sys.stdin)["runs"]
        if r["x"] + r["width"] / 2 < 260 and r["y"] > 90 and word in r["text"].lower()]
if not runs:
    raise SystemExit(1)
r = min(runs, key=lambda r: r["y"])
print("{},{}".format(round(r["x"] + r["width"] / 2), round(r["y"] + r["height"] / 2)))
' "$1"
}

# Show the channel titled $1, by its sidebar row or else the command palette.
show() {
    local tries=0 point
    until point=$(sidebar_row "$1"); do
        tries=$((tries + 1))
        [ "$tries" -lt 10 ] || break
        sleep 2
    done
    if [ "$tries" -lt 10 ]; then
        evidence drive click "$point" >/dev/null
    else
        evidence drive key ctrl+shift+p >/dev/null
        evidence drive wait 'Search commands' --timeout 5 >/dev/null
        evidence drive type "# $1" >/dev/null
        evidence drive key Return >/dev/null
    fi
    sleep 2
}

# Start agent $1 with provider $2 in a new channel titled $3, prompted $4.
spawn() {
    local id
    id=$(channel "$3")
    evidence cli --json agent spawn --provider "$2" --surface chat --name "$1" \
        --repository "$fixture/home/project" --channel "$id" --prompt "$4" >/dev/null
}

# The transcript's notices ("N") and peer-message rows ("M"), top to
# bottom, as the window reads now. Only the transcript's runs count, right
# of the sidebar.
transcript_order() {
    evidence drive --json observe 2>/dev/null | /usr/bin/python3 -c '
import json, sys
runs = [r for r in json.load(sys.stdin)["runs"] if r["x"] > 260]
marks = []
for r in runs:
    text = r["text"].lower()
    if "stopped this" in text or "you stopped" in text:
        marks.append((r["y"], "N"))
    elif "message from" in text or "release notes" in text or "from release" in text:
        marks.append((r["y"], "M"))
# A row the reader splits in two reads once.
order, last = [], None
for y, mark in sorted(marks):
    if last and last[1] == mark and y - last[0] < 12:
        continue
    order.append(mark)
    last = (y, mark)
print("".join(order))
'
}

# The person stops the lead's turn while Claude Code holds the message
# steered into it, and the stopped turn takes it in. The notice may wait a
# moment for Claude Code to say so, then shows; the message, once the late
# answer says the turn took it, goes in above it, and the notice still shows
# once.
stopped_case() {
    local seconds=${COURIER_SCENE_STOP_ANSWER_SECONDS:-12} timeline started now order final= alone=false
    timeline=$CAGENTS_EVIDENCE_TASK/logs/stopped-timeline-$SIDE.txt
    mkdir -p "${timeline%/*}"
    : >"$config/fixture-stop-takes-steers"
    printf '%s\n' "$seconds" >"$config/fixture-stop-answer-seconds"
    show 'Release lead'
    await "$working" 30
    shot stopped-working
    log stopped
    # The Stop control, or Escape in the composer where it cannot be read.
    if ! evidence drive click 'Cancel active turn' >/dev/null 2>&1; then
        evidence drive click "$composer" >/dev/null
        evidence drive key Escape >/dev/null
    fi
    started=${EPOCHREALTIME/./}
    # The notice shows within its wait of 1.5 s, well before the answer.
    await 'stopped this|You stopped' 6
    shot stopped-notice
    : >"$timeline"
    # About every two seconds, as each reading takes its own time, until the
    # answer has come and gone. "?" is a reading that failed.
    while :; do
        now=$(( (${EPOCHREALTIME/./} - started) / 1000 ))
        order=$(transcript_order) || order='?'
        printf '%sms: %s\n' "$now" "$order" >>"$timeline"
        # The notice shown alone while the answer is still out.
        if [ "$order" = N ] && [ "$now" -lt $(( seconds * 1000 )) ]; then alone=true; fi
        case $order in
            *N*N*)
                log "the notice shows twice: $order"
                evidence shot debug-duplicate || :
                exit 1
                ;;
        esac
        if [ "$now" -ge $(( seconds * 1000 + 4000 )) ]; then
            final=$order
            break
        fi
        sleep 1
    done
    await 'Message from|from Release|Release notes' 10
    shot stopped-message
    log "timeline: $(tr '\n' ' ' <"$timeline")"
    if [ "$SIDE" = after ] && [ "$alone" = false ]; then
        log 'the notice never showed alone while the answer was out'
        exit 1
    fi
    case $SIDE:$final in
        after:*M*N*) ;;
        after:*)
            log "the message is not above the notice: $final"
            exit 1
            ;;
    esac
}

evidence cli project open "$fixture/home/project" >/dev/null
sleep 2
rm -f "$config/fixture-frames.jsonl" "$config/fixture-run-once" "$config/fixture-reply.md" \
    "$config/fixture-queue-seconds" "$config"/fixture-release.* \
    "$config/fixture-stop-takes-steers" "$config/fixture-stop-answer-seconds"
# A send left for a later turn would run there, and a held Claude lead goes
# on.
trap 'rm -f "$config/fixture-run-once"; touch "$config/fixture-release.steered" "$config/fixture-release.done"' EXIT
# How each side's sender row says the message went, in its tooltip: "Went
# into the turn they are working on", "Started their next turn" or "Arrives
# when they are idle", matched on fragments the reader keeps together, as it
# splits a line where it likes.
if [ "$SIDE" = after ] && [ -n "${COURIER_SCENE_QUEUE_SECONDS:-}" ]; then
    steered='next step|Handed to|arrives at'
    prompted='their next|next turn'
elif [ "$SIDE" = after ]; then
    steered='into the|the turn|working on'
    prompted='their next|next turn'
else
    steered='are idle|when they|Arrives'
    # An idle agent's conversation took it as "Started a run for them".
    prompted='are idle|when they|Arrives'
fi
# The stopped case compares revisions that both steer, so either side's row
# may say any of these.
case $cases in
    *' stopped '*) steered='into the|the turn|working on|next step|Handed to|arrives at' ;;
esac
# A synthetic Claude's first turn otherwise stays open after its answer.
printf '%s\n' 3 >"$config/fixture-first-turn-seconds"

# The lead's build outlasts the scene, so its turn is still running when the
# message reaches it. A turn that answers the agent's spawn prompt answers a
# correlated run, which a message must not change, so the person starts the
# long turn.
case $lead in
    agy)
        printf '%s\n' 600 >"$acp/background-seconds"
        answered='Fake answer'
        working='Waiting for it'
        ;;
    claude)
        answered='submission|logs'
        working='make release|make|Build the'
        ;;
    codex)
        jq -n '{name: "Release lead", items: [], answer: "The release is tagged."}' \
            >"$codex_home/fixture-turn.json"
        touch "$codex_home/fixture-user-items"
        rm -f "$codex_home/fixture-plan"
        answered='tagged'
        working='running items|Check the'
        ;;
esac
spawn release-lead "$lead" 'Release lead' 'Lead the release.'
show 'Release lead'
await "$answered" 60
sleep 8
case $lead in
    claude)
        # The build is a Bash call, held until the scene lets it go on: then
        # Claude Code takes what was steered in at the turn's next step.
        jq -cn '
            {type: "assistant", uuid: "lead-build-@TURN@", message: {id: "lead-build-@TURN@", role: "assistant",
             content: [{type: "tool_use", id: "lead-build-@TURN@", name: "Bash",
                        input: {command: "make release", description: "Build the release"}}]}},
            {_await: "steered"},
            {type: "user", uuid: "lead-built-@TURN@", message: {role: "user",
             content: [{type: "tool_result", tool_use_id: "lead-build-@TURN@", content: "Release build finished."}]}},
            {_await: "done"}' >"$config/fixture-frames.jsonl"
        ;;
    codex) printf '%s\n' 600 >"$codex_home/fixture-plan" ;;
esac
evidence drive click "$composer" >/dev/null
evidence drive type 'Run the release build in the background, then tag the release.' >/dev/null
evidence drive key Return >/dev/null
# Its turn runs until the build ends.
await "$working" 90
# Only the lead's turn builds; the senders' turns answer.
rm -f "$config/fixture-frames.jsonl"
if [ -n "${COURIER_SCENE_QUEUE_SECONDS:-}" ]; then
    printf '%s\n' "$COURIER_SCENE_QUEUE_SECONDS" >"$config/fixture-queue-seconds"
fi
sleep 3

log steered
printf '%s\n' 'Told the release lead the checks passed.' >"$config/fixture-reply.md"
printf '%q send release-lead %q\n' "$cli" 'The checks passed on main; tag the release when the build is done.' \
    >"$config/fixture-run-once"
spawn release-notes claude 'Release notes' 'Tell the release lead the checks passed.'
show 'Release notes'
await 'checks passed\.$|Told the release' 90
if [ -n "$receipt_lock_ms" ]; then
    show 'Release lead'
    /usr/bin/python3 "$here/courier-receipt-lock.py" \
        "$fixture/data/cagents-development/workspace-model.mailbox-frames.sqlite3" \
        "$config/fixture-release.steered" --hold-ms "$receipt_lock_ms" |
        tee "$CAGENTS_EVIDENCE_TASK/logs/receipt-lock-$SIDE.txt"
    await 'Thanks, that|changes what|take it into' 30
    if [ "$SIDE" = after ] || [ "$receipt_lock_ms" -lt 250 ]; then
        await 'Message from|sage from' 15
    elif [ "$receipt_lock_ms" -ge 650 ]; then
        await 'cagents message|cagents reply|Reply with' 15
    fi
    shot courier-receipt
    exit 0
fi
row_shot steered-sender "$steered"
rm -f "$config/fixture-queue-seconds"
case $cases in
    *' stopped '*)
        stopped_case
        exit 0
        ;;
esac
touch "$config/fixture-release.steered"
show 'Release lead'
if [ "$SIDE" = after ]; then
    # The peer-message row's title or the lead's answer to it; the reader
    # splits "Message from" where it likes.
    await 'Message|cagents message' 60
else
    sleep 5
fi
shot steered-recipient

case $cases in
    *' prompted '*) ;;
    *) exit 0 ;;
esac
log prompted
await_idle 'Release notes' 60
# The person's own conversation, in a new channel: no agent hosts it, so a
# message reaches it as a prompt rather than as an agent's run.
sessions() {
    evidence cli --json sessions --all |
        jq -r '[.. | objects | select(.state? != null and .id? != null and .agent? == null) | .id] | sort | .[]'
}
known=$(sessions)
printf '%s\n' 'The summary is drafted.' >"$config/fixture-reply.md"
# A new channel opens selected, on a Claude chat.
evidence drive key ctrl+shift+g >/dev/null
await 'Your conversation|appears here' 30
evidence drive click "$composer" >/dev/null
evidence drive type 'Draft the changelog summary.' >/dev/null
evidence drive key Return >/dev/null
await 'drafted' 90
desk=
for _ in $(seq 30); do
    desk=$(comm -13 <(printf '%s\n' "$known") <(sessions) | head -n 1)
    [ -z "$desk" ] || break
    sleep 2
done
[ -n "$desk" ] || { log 'the person'"'"'s conversation is not listed'; exit 1; }
for _ in $(seq 30); do
    evidence cli --json sessions --all |
        jq -e --arg id "$desk" 'any(.. | objects | select(.id? == $id); .state == "idle")' >/dev/null &&
        break
    sleep 2
done
# Both the sender's turn and the one its message starts answer with it.
printf '%s\n' 'The changelog summary is on its way.' >"$config/fixture-reply.md"
printf '%q send %q %q\n' "$cli" "$desk" 'Send me the summary for the changelog.' \
    >"$config/fixture-run-once"
spawn changelog claude 'Changelog' 'Ask for the changelog summary.'
show 'Changelog'
await 'its way|way\.$' 90
row_shot prompted-sender "$prompted"
rm -f "$config/fixture-run-once"
# The person's conversation, whose channel its first prompt named.
show 'Draft the changelog summary'
if [ "$SIDE" = after ]; then
    await 'Message|cagents message' 60
else
    sleep 5
fi
shot prompted-recipient
