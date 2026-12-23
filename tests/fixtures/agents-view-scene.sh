#!/bin/bash
# The Work pane's Agents view with something in every group, then with
# many more agents: chats waiting on a question and an approval, out of
# usage, failed, working and done, one whose three helpers are still at it
# (one of them asking something), across five projects.
#
# Run in a session, from a steps file or a shell on the build host, with
# CAGENTS_EVIDENCE_TASK naming a scripts/native-evidence task (see "Native
# evidence" in docs/development.md):
#
#   scripts/native-evidence start after --width 1600 --limit 1800
#   tests/fixtures/agents-view-scene.sh theme dark  # optional: reopens the window
#   tests/fixtures/agents-view-scene.sh open        # the view with no agents
#   tests/fixtures/agents-view-scene.sh live        # one or more of each kind
#   tests/fixtures/agents-view-scene.sh width 900   # the window, then `width 1600`
#   tests/fixtures/agents-view-scene.sh many 25     # that many finished, read chats more
#
# `many` puts its chats in a channel for each project and marks them read, so
# most of them fold into the view's last line, as finished work does. Each stays
# running and holds up to two of the user's inotify instances
# (`fs.inotify.max_user_instances`, 256 on the build host), which every session
# there shares: 25 fold some and scroll the list. Ask for hundreds only to
# measure, with nobody else capturing.
#
# Every other chat has a channel of its own, which names it. The agents are
# synthetic (tests/fixtures/chat-composer-claude.sh) and every name is
# invented. They all start as the scene runs, so their times are minutes apart
# at most. A stopped session keeps no running agent, so `live` runs in every
# session.
set -euo pipefail
. "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
require_fixture_home CLAUDE_CONFIG_DIR "$CAGENTS_EVIDENCE_TASK/fixture/home/.claude"

here=$(cd -- "$(dirname -- "$0")/../.." && pwd)
evidence() { "${CAGENTS_EVIDENCE_TOOL:-$here/scripts/native-evidence}" "$@"; }
: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"
fixture=$CAGENTS_EVIDENCE_TASK/fixture
config=$fixture/home/.claude
frames=$config/fixture-frames.jsonl
turns=$config/fixture-turns.jsonl
projects=$fixture/projects
require_fixture_home CLAUDE_CONFIG_DIR "$frames"
require_fixture_home CLAUDE_CONFIG_DIR "$turns"

names=(atlas billing-service design-system edge-proxy journal)

ensure_projects() {
    local name
    # The turn log must exist before the agents start.
    mkdir -p "$config" "$projects"
    : >>"$turns"
    for name in "${names[@]}"; do
        [ ! -e "$projects/$name/.git" ] || continue
        evidence env sh -c '
            set -e
            export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
            git init --quiet --initial-branch=main "$1"
            cd "$1"
            printf "# %s\n" "${1##*/}" >README.md
            git add -A
            git -c user.name=Fixture -c user.email=fixture@example.invalid commit --quiet -m "Initial commit"
        ' sh "$projects/$name"
        evidence cli project open "$projects/$name" >/dev/null
    done
}

# What a chat says before anything else it does: an answer that reports its
# usage, which is where the view's times come from.
said() {
    jq -cn --arg text "$1" '
        {input_tokens:4200,cache_creation_input_tokens:4200,cache_read_input_tokens:0,
         cache_creation:{ephemeral_5m_input_tokens:4200}} as $usage
        | {type:"stream_event",event:{type:"message_start",message:{id:"said-@TURN@",role:"assistant",usage:$usage}}},
          {type:"assistant",uuid:"said-@TURN@",message:{id:"said-@TURN@",role:"assistant",
           content:[{type:"text",text:$text}],usage:($usage + {output_tokens:180})}}'
}

result() {
    jq -cn --arg error "${1:-}" '
        {type:"result",uuid:"scene-result-@TURN@"}
        + if $error == "" then {subtype:"success",is_error:false,result:"Done."}
          else {subtype:"error_during_execution",is_error:true,errors:[$error]} end'
    printf '%s\n' '{"_end":true}'
}

tool() {
    jq -cn --arg tool "$1" --argjson input "$2" '
        {type:"control_request",request_id:"request-@TURN@",
         request:{subtype:"can_use_tool",tool_name:$tool,tool_use_id:"tool-@TURN@",input:$input}}'
}

# A command the agent runs, still at it.
running() {
    jq -cn --arg command "$1" '
        {type:"assistant",uuid:"running-@TURN@",message:{id:"running-@TURN@",role:"assistant",
         content:[{type:"tool_use",id:"running-tool-@TURN@",name:"Bash",
                   input:{command:$command,description:"Run the tests"}}],
         usage:{input_tokens:4200,output_tokens:180}}}'
}

# written STATE TEXT FILE: the frames the next agent's first turn plays. They
# replace the last agent's by renaming, so a turn that has opened those keeps
# them.
written() {
    {
        case $1 in
            working)
                said "${2:-I will start with the tests that cover it.}"
                running 'cargo test'
                ;;
            finished) said "$2"; result ;;
            failed) said 'Running the tests.'; result "$2" ;;
            limited) said 'Reading the exporter.'; result "You've hit your limit · resets 6pm" ;;
            approval)
                said 'The change is ready to try.'
                tool Bash "$(jq -cn --arg command "$2" '{command:$command,description:"Try the release"}')"
                ;;
            question)
                said 'Both orders are ready.'
                tool AskUserQuestion "$(jq -cn --arg question "$2" '{questions:[{question:$question,header:"Order",multiSelect:false,options:[{label:"Yes",description:"The first one"},{label:"No",description:"The second one"}]}]}')"
                ;;
        esac
        case $1 in
            working | approval | question) printf '%s\n' '{"_sleep":3600}' ;;
        esac
    } >"$3.next"
    mv -f -- "$3.next" "$3"
}

# taken: how many turns of the synthetic agents have opened their frames.
taken() { grep -c '"event":"frames"' "$turns" 2>/dev/null || :; }

wait_taken() {
    for _ in $(seq 240); do
        [ "$(taken)" -ge "$1" ] && return
        sleep 0.5
    done
    echo "agents-view-scene: $(taken) of $1 agents started their turn" >&2
    return 1
}

# spawned PROJECT TITLE PROMPT: a chat in a channel of its own; prints its
# agent's ID.
spawned() {
    local channel
    channel=$(evidence cli --json channel spawn --repository "$projects/$1" --title "$2" |
        jq -er '.data.channel.id')
    evidence cli --json agent spawn --provider claude --model haiku --surface chat \
        --repository "$projects/$1" --channel "$channel" --prompt "$3" |
        jq -er '.data.agent.id'
}

# agent STATE PROJECT TITLE PROMPT [TEXT]
agent() {
    local before
    before=$(taken)
    written "$1" "${5:-}" "$frames"
    spawned "$2" "$3" "$4" >/dev/null
    wait_taken $((before + 1))
}

# A chat that starts three helpers and answers while they are still at work.
lead() {
    local before
    before=$(taken)
    written working '' "$config/scene-helper-1.jsonl"
    written working '' "$config/scene-helper-2.jsonl"
    written question 'Can the staging certificate expire a day early?' "$config/scene-helper-3.jsonl"
    cat >"$config/scene-helpers.sh" <<'HELPERS'
set -e
config=$1
taken() { grep -c '"event":"frames"' "$config/fixture-turns.jsonl" || :; }
n=0
for name in survey-certificates renew-staging check-expiry-alerts; do
    n=$((n + 1))
    before=$(taken)
    mv -f -- "$config/scene-helper-$n.jsonl" "$config/fixture-frames.jsonl"
    cagents agent spawn --name "$name" --model haiku --surface chat "$(printf %s "$name" | tr - ' ')"
    tries=0
    while [ "$(taken)" -le "$before" ] && [ "$tries" -lt 60 ]; do
        sleep 0.5
        tries=$((tries + 1))
    done
done
rm -f -- "$config/fixture-frames.jsonl"
HELPERS
    # With no frames the turn runs this, answers, and ends a second later.
    rm -f -- "$frames"
    printf '1\n' >"$config/fixture-first-turn-seconds"
    printf 'Three helpers are renewing the certificates.\n' >"$config/fixture-reply.md"
    printf "sh '%s' '%s'\n" "$config/scene-helpers.sh" "$config" >"$config/fixture-run-once"
    spawned edge-proxy 'Renew the certificates' 'Renew certificates before they expire' >/dev/null
    wait_taken $((before + 3))
    sleep 5
    rm -f -- "$config/fixture-first-turn-seconds" "$config/fixture-reply.md"
}

cmd_live() {
    ensure_projects
    agent finished billing-service 'Discuss pricing' 'Compare the two pricing options' 'Two options compared, with what each one costs.'
    agent finished atlas 'Save queries' 'Let people save queries' 'Queries can be saved, renamed and shared.'
    agent finished atlas 'Fix the login timeout' 'Sessions end too early' 'Sessions now last as long as the token does.'
    agent finished journal 'Offline mode' 'Make edits work offline' 'Edits made offline now sync when the connection returns.'
    agent failed billing-service 'Prorate upgrades' 'Prorate a plan change mid-month' 'The test runner crashed.'
    agent limited design-system 'Dark palette' 'Add a dark palette'
    agent limited billing-service 'Export taxes' 'Export the tax report'
    agent approval atlas 'Refactor the query parser' 'Split the parser out' 'cargo publish --dry-run'
    agent question atlas 'Rank search results' 'Improve the ranking' 'Should recency outweigh click-through?'
    lead
    agent working journal 'Resolve sync conflicts' 'Merge edits made on two devices' 'Two devices can edit the same line, so I am testing that case first.'
    agent working atlas 'Speed up the index build' 'Make the nightly index faster' 'Most of the time goes to reading files twice. Measuring a cache.'
    rm -f -- "$frames"
    sleep 5
}

# The app reads its settings only as it starts, and its close button sits at
# the window's top right.
close_window() {
    evidence drive click "$((${SCENE_WIDTH:-1600} - 33)),21" >/dev/null
    evidence drive wait Projects --gone --timeout 20 >/dev/null
    sleep 1
}

reopen_window() {
    evidence relaunch >/dev/null 2>&1 &
    evidence drive wait Projects --timeout 90 >/dev/null
    sleep 5
}

cmd_theme() {
    close_window
    evidence env sh -c 'set -e
        settings=$XDG_CONFIG_HOME/cagents-development/settings.toml
        mkdir -p "${settings%/*}"
        touch "$settings"
        sed -i "/^app_theme *=/d" "$settings"
        printf "app_theme = \"%s\"\n%s\n" "$1" "$(cat "$settings")" >"$settings"' sh "$1"
    reopen_window
}

cmd_many() {
    local count=${1:-25} before n tries channel=()
    local verbs=(cache document test simplify trace validate batch rename retry log)
    local things=(session-tokens invoice-totals colour-ramp proxy-headers note-editor
        search-filters refund-emails icon-sizes rate-limits export-queue
        signup-form webhook-retries focus-rings health-checks shared-folders
        query-plans tax-regions empty-states request-logs image-uploads)
    local titles=('Search chores' 'Billing chores' 'Token audit' 'Proxy audit' 'Editor chores')
    ensure_projects
    # The daemon stops older idle chats at its limit, which would then not be
    # the running ones this scene is for.
    evidence cli chat capacity set $((count + 64)) >/dev/null
    close_window
    for n in "${!names[@]}"; do
        channel[n]=$(evidence cli --json channel spawn --repository "$projects/${names[n]}" --title "${titles[n]}" |
            jq -er '.data.channel.id')
    done
    before=$(taken)
    written finished 'It is in place, with tests.' "$frames"
    for ((n = 0; n < count; n++)); do
        # One caller may have eight runs unsettled, which `live` half fills.
        for tries in $(seq 60); do
            evidence cli --json agent spawn --provider claude --model haiku --surface chat \
                --name "${verbs[n / 20 % 10]}-${things[n % 20]}" --repository "$projects/${names[n % 5]}" \
                --channel "${channel[n % 5]}" --prompt "Work on item $n" >"$config/scene-spawned.json" 2>&1 && break
            grep -q '"queue_full"' "$config/scene-spawned.json" && [ "$tries" -lt 60 ] || {
                cat "$config/scene-spawned.json" >&2
                return 1
            }
            sleep 0.5
        done
    done
    wait_taken $((before + count))
    sleep 3
    rm -f -- "$frames"
    reopen_window
    for n in "${titles[@]}"; do
        evidence drive click --button right "Open channel $n" >/dev/null
        evidence drive wait 'Mark as read' --timeout 10 >/dev/null
        evidence drive click 'Mark as read' >/dev/null
        sleep 1
    done
}

# The window's width, within the session's own.
cmd_width() {
    evidence nested niri msg action set-column-width "$1"
    sleep 2
}

# A window that has only just opened can miss the first shortcut, and text
# recognition reads the palette's placeholder or an entry, depending on the
# theme.
cmd_open() {
    local opened=false words
    ensure_projects
    for _ in 1 2 3 4 5; do
        evidence drive key ctrl+shift+p >/dev/null
        for words in 'Search commands' 'Open settings'; do
            if evidence drive wait "$words" --timeout 3 >/dev/null 2>&1; then
                opened=true
                break 2
            fi
        done
        # Close a palette that opened too late to be seen.
        evidence drive key Escape >/dev/null
        sleep 2
    done
    [ "$opened" = true ] || { echo 'agents-view-scene: the command palette did not open' >&2; return 1; }
    evidence drive type 'Open Agents' >/dev/null
    evidence drive key Return >/dev/null
    # The view reads the sessions every few seconds.
    sleep 6
}

case ${1:-} in
    live) cmd_live ;;
    many) cmd_many "${2:-}" ;;
    open) cmd_open ;;
    theme) cmd_theme "${2:?dark or light}" ;;
    width) cmd_width "${2:?a width in pixels}" ;;
    *) sed -n '2,/^set /{/^#/p}' "$0" >&2; exit 2 ;;
esac
