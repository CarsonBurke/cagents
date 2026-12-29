#!/bin/bash
# The scene behind the website's screenshots: the website seed's ten projects,
# three Claude Code accounts and one Codex account with usage to compare, a
# channel where Claude Code fixes a token refresh race while Codex adds its
# regression test, and a Work board with cards in every column. What each
# project is working on is written out in scripts/fixture_workspace/scenes.py.
# Every login is an invented example.test address and every
# path lies under the fixture's HOME, so the app shows it from ~.
#
# Run from a checkout on the build host, with CAGENTS_EVIDENCE_TASK naming a
# scripts/native-evidence task (see "Native evidence" in docs/development.md):
#
#   scripts/native-evidence build after .
#   tests/fixtures/website-scene.sh prepare     # on the day, with no session
#   scripts/native-evidence start after --width 3000 --height 1900 \
#       --acp --codex tool-rows
#   scripts/native-evidence nested niri msg output winit scale 2
#   tests/fixtures/website-scene.sh live        # each session
#   tests/fixtures/website-scene.sh automations # after live, for the dialog
#   tests/fixtures/website-scene.sh cli         # after live, for the CLI frames
#   tests/fixtures/website-scene.sh terminals   # or this, for agent terminals,
#   tests/fixtures/website-scene.sh terminal-agents # then this, once per terminal
#   tests/fixtures/website-scene.sh hero-prepare # in a task of its own, then
#   tests/fixtures/website-scene.sh hero        # this instead of live
#
# `prepare` seeds the website profile, writes the provider homes, saves the
# device build-server with projects and histories of its own and switches the
# offline forge on, so the app finds avatars as it starts, sets the dark theme
# and what the usage meters count, then saves the seed. The seeded chats date
# from then, so run it on the day of the pictures.
#
# `live` writes the homes again, so reset times count from now, dates the
# worktrees for the Work board (website-scene.py board), links the two extra
# Claude Code accounts, names them Work and Side project, Claude Code's own
# login Personal and Codex's ChatGPT, and starts the channel's two chats, and
# a chat on the work account in acme-api's feat-webhook-retries worktree.
# Those finish their first turn within seconds and stay idle, so the dark and
# light frames of a scene, taken one after the other from the same window,
# show the same content. Then it starts agents for the board: Work's Claude
# Code and Codex stay busy for 50 minutes, on acme-api's audit export and
# billing-service's invoice PDFs, and Side project's waits for its plan's
# approval in web-dashboard. It prints the channel's id. docs/fixtures.md
# ("The website scene") explains how to switch theme between frames.
#
# Photograph the Work board after `live`. `board` is live's step that dates
# the worktrees, by itself: it starts no agents, so no picture needs it. `cli`
# reads every Claude Code account's usage afresh, just before the CLI frames,
# so `cagents ls` shows what each has left. `automations` saves and enables
# two automations in acme-api for the Automations dialog; run it after `live`,
# with the daemon up. `terminals` and then `terminal-agents` set up agent CLIs
# in terminal panes: Claude Code and Codex busy side by side in a
# billing-service channel, and Claude Code in acme-api stopped at a permission
# prompt. Their turns are in website-scene/*-terminal-turns.json and stay on
# screen until the session ends.
#
# `hero` is the website's first image, in a task of its own with no seed:
# five projects with their owners' avatars and nine agents across Claude
# Code, Codex, Antigravity and Muse. acme-api's "Fix the token refresh race"
# channel holds a Claude Code chat that fixed the race and opened #148, beside
# Codex still running the suite; Work's Claude Code stays busy in the
# feat-webhook-retries worktree, whose #143 is approved; Side project's waits
# for its plan's approval in web-dashboard; the rest have finished. Every
# turn's content is under website-scene/hero/, and the busy ones stay busy
# for 50 minutes. It prints the channel's id.
set -euo pipefail
fixture_guard=$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh
. "$fixture_guard"
: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"
require_fixture_home CLAUDE_CONFIG_DIR "$CAGENTS_EVIDENCE_TASK/fixture/home/.claude"

here=$(cd -- "$(dirname -- "$0")/../.." && pwd)
evidence() { "${CAGENTS_EVIDENCE_TOOL:-$here/scripts/native-evidence}" "$@"; }
fixture=$CAGENTS_EVIDENCE_TASK/fixture

# Runs a command that asks the app for something, and asks again for up to 30
# seconds while the refusal says it may: the daemon answers daemon_busy while
# it restores the session's panes, and store_busy while another write holds
# its store. Each command below is one that asking again cannot do twice.
patiently() {
    local error
    for _ in $(seq 30); do
        # The reply is on stdout; a refusal's JSON on stderr.
        if { error=$("$@" 2>&1 >&3); } 3>&1; then
            return
        fi
        jq -Rne 'any(inputs | fromjson? | (.error.details)? // empty; .retryable == true or .code == "daemon_busy")' \
            <<<"$error" >/dev/null 2>&1 || break
        sleep 1
    done
    printf '%s\n' "$error" >&2
    return 1
}
# The ID a reply on stdin holds at a jq path. Stops at a reply without one.
#
# Take an ID in an assignment of its own, never inside another command's
# arguments: the shell runs that command even when finding the ID failed.
id_at() {
    local id
    id=$(jq -er "$1") && [ -n "$id" ] || {
        printf 'website-scene: a reply had no ID at %s\n' "$1" >&2
        return 1
    }
    printf '%s\n' "$id"
}
# Links a Claude Code home and prints the account's ID. Its retryable
# refusals come before the link is made.
link() {
    patiently evidence cli --json account link claude "$1" |
        id_at '[.. | strings | select(startswith("claude/"))] | first'
}
# The channel of that title, made unless an earlier try made it and only its
# answer was refused: title, then channel spawn's options.
find_or_spawn_channel() {
    local title=$1 channels found
    shift
    channels=$(evidence cli --json channel list) || return
    found=$(jq -c --arg title "$title" \
        'first(.data.channels[] | select(.title == $title)) | {data: {channel: .}}' <<<"$channels") || return
    if [ -n "$found" ]; then
        printf '%s\n' "$found"
    else
        evidence cli --json channel spawn --title "$title" "$@"
    fi
}
# A new channel's ID: project title [checkout].
channel() {
    local repository=$fixture/home/projects/$1
    patiently find_or_spawn_channel "$2" --repository "$repository" ${3:+--checkout "$3"} |
        id_at '.data.channel.id // .data.id'
}
# A new agent's ID: agent spawn's options and prompt. Its key makes every try
# the same request.
spawn_agent() {
    local key
    key=$(cat /proc/sys/kernel/random/uuid)
    patiently evidence cli --json agent spawn --idempotency-key "$key" "$@" | id_at '.data.agent.id'
}
# An agent in a channel: channel project provider prompt [option...].
agent() {
    local into=$1 repository=$fixture/home/projects/$2 provider=$3 prompt=$4
    shift 4
    spawn_agent --provider "$provider" --channel "$into" --repository "$repository" "$@" "$prompt"
}
# A channel of live's, in a worktree: project title worktree.
open_channel() {
    channel "$1" "$2" "$fixture/home/projects/$1/.worktrees/$3"
}
# An agent of live's in it: channel project worktree provider prompt [option...].
start() {
    local into=$1 name=$2 worktree=$3 provider=$4 prompt=$5
    shift 5
    [ "$provider" != claude ] || set -- --model default "$@"
    agent "$into" "$name" "$provider" "$prompt" --directory "$fixture/home/projects/$name/.worktrees/$worktree" "$@"
}
# The settings the pictures share: what each account has left, how much of its
# context a chat has used, and the dark theme.
write_settings() {
    mkdir -p "$fixture/config/cagents-development"
    printf '%s\n' 'schema_version = 3' 'app_theme = "dark"' 'account_usage_display = "left"' \
        'context_usage_display = "used"' >"$fixture/config/cagents-development/settings.toml"
}
scene=$here/tests/fixtures/website-scene.py
project=$fixture/home/projects/acme-api

case "${1:-}" in
prepare)
    # Dated from now, so chats and commits are as old as the board says.
    now=$(date +%s)
    evidence seed --profile website --seed 4 --epoch "$now"
    python3 -I "$scene" homes "$fixture"
    # A second computer for the device menu, named as a real one would be:
    # the fixture's ssh resolves every host under devices/ to its own daemon.
    # Its home keeps projects and agent histories of its own, which a window
    # on it lists in Resume conversation.
    evidence seed-device build-server --profile build-server --seed 5 --epoch "$now"
    write_settings
    printf '%s\n' '{"devices":[{"name":"build-server","host":"build-server"}]}' \
        >"$fixture/config/cagents-development/devices.json"
    # The same calm load on every machine, below the bar's amber at 80%, and
    # none of the build host's own.
    printf '%s\n' 'cpu=18,memory=42,disk=57' >"$fixture/device-stats"
    evidence save-seed
    ;;
board)
    python3 -I "$scene" board "$fixture"
    ;;
live)
    python3 -I "$scene" homes "$fixture"
    python3 -I "$scene" code "$fixture"
    python3 -I "$scene" board "$fixture"
    race=$project/.worktrees/fix-token-refresh-race
    python3 -I "$scene" regression-turn "$fixture" "$race"
    work=$(link '~/claude-work')
    side=$(link '~/claude-side')
    python3 -I "$scene" labels "$fixture"
    # Every agent works in a worktree: one in a project's main checkout would
    # put a card named `main` on the Work board.
    channel=$(open_channel acme-api 'Fix the token refresh race' fix-token-refresh-race)
    fixer=$(start "$channel" acme-api fix-token-refresh-race claude \
        'Fix the token refresh race in the auth middleware, then run the focused tests.')
    tester=$(start "$channel" acme-api fix-token-refresh-race codex \
        'Add a regression test for the refresh race.')
    # The editor's and the review's worktree, with the work account's chat.
    review=$(open_channel acme-api 'Review the empty-cart case' feat-webhook-retries)
    reviewer=$(start "$review" acme-api feat-webhook-retries claude \
        'Review the empty-cart case in src/api.rs.' --account "$work")
    # Once those have finished, agents that stay at work through the session
    # and one that waits for its plan's approval.
    evidence cli agent wait "$fixer" "$tester" "$reviewer" --timeout 60 >/dev/null || {
        printf 'website-scene: the first chats have not finished; stop the session and start it again\n' >&2
        exit 1
    }
    python3 -I "$scene" busy "$fixture"
    audit=$(open_channel acme-api 'Stream the audit log export' feat-audit-export)
    start "$audit" acme-api feat-audit-export claude 'Stream the audit log export as CSV.' --account "$work" >/dev/null
    charts=$(open_channel web-dashboard 'Dark mode for charts' feat-chart-dark-mode)
    start "$charts" web-dashboard feat-chart-dark-mode claude 'Plan dark mode for the charts and tables.' \
        --account "$side" >/dev/null
    invoices=$(open_channel billing-service 'Render invoices as PDF' feat-invoice-pdf)
    start "$invoices" billing-service feat-invoice-pdf codex 'Render invoices as PDF, with the same totals.' >/dev/null
    printf '%s\n' "$channel"
    ;;
hero-prepare)
    # Once, with no session: a seed of nothing but prepare's settings and calm
    # load, which the app and the daemon read as they start. A task with no
    # seed starts from nothing.
    mkdir -p "$fixture/home/.claude"
    write_settings
    printf '%s\n' 'cpu=18,memory=42,disk=57' >"$fixture/device-stats"
    evidence save-seed
    ;;
hero)
    projects=$fixture/home/projects
    python3 -I "$scene" homes "$fixture"
    python3 -I "$scene" hero-projects "$fixture"
    python3 -I "$scene" hero-homes "$fixture"
    work=$(link '~/claude-work')
    side=$(link '~/claude-side')
    python3 -I "$scene" labels "$fixture"
    for name in acme-api billing-service infra ml-pipeline web-dashboard; do
        evidence cli project open "$projects/$name" >/dev/null
    done
    # An agent in a channel of its own: project title provider prompt [option...].
    task() {
        local into
        into=$(channel "$1" "$2") || return
        agent "$into" "$1" "${@:3}"
    }
    # Finished, and so unread, before the channel the window shows. Codex
    # finishes its card retries before its home switches to the busy turn.
    task billing-service 'Retry declined card payments' codex \
        'Retry soft card declines with backoff, and keep failing hard declines at once.' >/dev/null
    task infra 'Rotate the staging certificates' agy \
        'Rotate the staging certificates using the existing tools in staging/.' >/dev/null
    task ml-pipeline 'Hold out an evaluation split' agy \
        'Hold out a stratified evaluation split using the existing tools in pipeline/.' >/dev/null
    task web-dashboard 'Speed up the first paint' muse \
        'Profile the first paint and share your thoughts on what to defer.' >/dev/null
    task web-dashboard 'Dark mode for charts' claude \
        'Plan dark mode for the charts and tables.' --account "$side" >/dev/null
    task acme-api 'Paginate /v2/orders' agy \
        'Page /v2/orders by opaque cursor using the existing tools in src/api.' >/dev/null
    webhooks=$projects/acme-api/.worktrees/feat-webhook-retries
    spawn_agent --provider claude --account "$work" --worktree "$webhooks" \
        'Retry failed webhooks with jittered backoff, up to six attempts.' >/dev/null
    race=$projects/acme-api/.worktrees/fix-token-refresh-race
    id=$(channel acme-api 'Fix the token refresh race' "$race")
    fixer=$(agent "$id" acme-api claude \
        'Fix the token refresh race in the auth middleware, then run the focused tests.' \
        --directory "$race")
    evidence cli agent wait "$fixer" --timeout 60 >/dev/null || :
    python3 -I "$scene" hero-turn "$fixture" pr
    evidence cli agent send "$fixer" 'Yes, open it.' >/dev/null
    sleep 5
    python3 -I "$scene" hero-turn "$fixture" regression "$race"
    agent "$id" acme-api codex 'Add a regression test for the race, then run the suite.' \
        --directory "$race" >/dev/null
    # A fresh usage reading of every account, for the status bar.
    evidence cli --json account list | jq -er '.data.accounts[].id' |
        while read -r account; do
            evidence cli account info --account "$account" --refresh </dev/null >/dev/null || :
        done
    printf '%s\n' "$id"
    ;;
cli)
    # Just before the CLI frames: a fresh usage reading of every Claude Code
    # account, so `cagents ls` lists what each has left rather than a stale
    # or unknown allowance.
    python3 -I "$scene" homes "$fixture"
    python3 -I "$scene" omp-record "$fixture"
    evidence cli --json account list --provider claude |
        jq -er '.data.accounts[].id' |
        while read -r account; do
            evidence cli account info --account "$account" --refresh </dev/null >/dev/null
        done
    ;;
automations)
    for name in triage dependencies; do
        definition=$fixture/automation-$name.json
        python3 -I "$scene" automation "$fixture" "$project" "$name" >"$definition"
        created=$(evidence cli --json automation create --definition "$definition")
        id=$(jq -er '[.. | objects | select(has("revision")) | .id] | first' <<<"$created")
        revision=$(jq -er '[.. | objects | select(has("revision")) | .revision] | first' <<<"$created")
        evidence cli automation enable "$id" --revision "$revision" --confirm >/dev/null
    done
    ;;
terminals)
    # Agent CLIs at work in terminal panes: a billing-service channel for
    # Claude Code and Codex, and Claude Code in acme-api waiting for
    # permission to run a command, which the window adopts on its own. Each
    # CLI is the fixture's interactive one, started on its prompt.
    python3 -I "$scene" homes "$fixture"
    evidence cli channel spawn --repository "$fixture/home/projects/billing-service" \
        --title 'Cut the invoice export'"'"'s memory' >/dev/null
    evidence cli terminal spawn --cwd "$project" -- \
        claude 'Run the ignored webhook integration tests and fix what fails.' >/dev/null
    ;;
terminal-agents)
    # After `terminals`, with that channel open: run once after opening its
    # first terminal (Ctrl+Shift+T), which starts Claude Code there, and again
    # after opening the second, which starts Codex. The CLI lists terminals in
    # no pane order, so taking one shell at a time is what puts Claude Code on
    # the left. A terminal the window adopts is a pane of no channel, so the
    # CLIs are typed into shells the channel already holds.
    billing=$fixture/home/projects/billing-service
    # The CLI abbreviates the fixture home in displayed paths.
    listed=$(evidence cli terminal list)
    listed=${listed//"~/projects/billing-service"/"$billing"}
    mapfile -t shells < <(awk -v directory="$billing" '$2 == "running" && $NF == directory && $(NF-1) == "billing-service" && $(NF-2) == "·" { print $1 }' <<<"$listed")
    agents=$(awk -v directory="$billing" '$2 == "running" && $NF == directory && $(NF-2) != "·" { count++ } END { print count + 0 }' <<<"$listed")
    [ "${#shells[@]}" -eq 1 ] && [ "$agents" -le 1 ] || {
        printf 'website-scene: open one new terminal in the billing-service channel before each run (found %s shells, %s agents)\n' "${#shells[@]}" "$agents" >&2
        exit 1
    }
    if [ "$agents" -eq 0 ]; then
        evidence cli terminal write "${shells[0]}" \
            "clear; exec claude 'Profile the invoice export and cut its memory use.'"$'\n' >/dev/null
    else
        evidence cli terminal write "${shells[0]}" \
            "clear; exec codex 'Add a test that exports 10k invoices and checks the CSV header and totals.'"$'\n' >/dev/null
    fi
    ;;
*)
    sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//' >&2
    exit 2
    ;;
esac
