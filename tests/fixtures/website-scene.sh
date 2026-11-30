#!/bin/bash
# The scene behind the website's screenshots: the website seed's ten projects,
# three Claude Code accounts and one Codex account with usage to compare, a
# channel where Claude Code fixes a token refresh race while Codex adds its
# regression test, and a Work board with cards in Active, In progress, In
# review and Stale. Every login is an invented example.test address and every
# path lies under the fixture's HOME, so the app shows it from ~.
#
# Run from a checkout on the build host, with CAGENTS_EVIDENCE_TASK naming a
# scripts/native-evidence task (see "Native evidence" in docs/development.md):
#
#   scripts/native-evidence build after .
#   tests/fixtures/website-scene.sh prepare     # once, with no session
#   scripts/native-evidence start after --width 3200 --height 2000 \
#       --acp --codex tool-rows
#   scripts/native-evidence nested niri msg output winit scale 2
#   tests/fixtures/website-scene.sh live        # each session
#   tests/fixtures/website-scene.sh board       # or this, for the Work board
#   tests/fixtures/website-scene.sh automations # after live, for the dialog
#   tests/fixtures/website-scene.sh terminals   # or this, for agent terminals
#
# `prepare` seeds the website profile, writes the provider homes and switches
# the offline forge on, so the app finds avatars as it starts, then saves the
# seed. `live` writes the homes again, so reset times count from now, dates
# the worktrees for the Work board (website-scene.py board), links the two
# extra Claude Code accounts and starts the channel's two chats, and a chat on
# the work account in acme-api's feat-webhook-retries worktree. It prints the
# channel's id. The chats finish their first turn within seconds and stay
# idle, so the dark and light frames of a scene, taken one after the other
# from the same window, show the same content. docs/fixtures.md ("The website
# scene") explains how to switch theme between them. `board` only dates the
# worktrees, for a session of the Work board alone: without live's chats, no
# card's age is counted in minutes, so it reads the same in both frames.
# `automations` saves and enables two automations in acme-api for the
# Automations dialog; run it after `live`, with the daemon up. `terminals`
# writes the homes and starts agent CLIs in terminal panes: Claude Code and
# Codex busy side by side in a billing-service channel, and a channel in
# acme-api whose Claude Code stopped at a permission prompt. Their turns are in
# website-scene/*-terminal-turns.json and stay on screen until the session ends.
set -euo pipefail
fixture_guard=$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh
. "$fixture_guard"
: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"
require_fixture_home CLAUDE_CONFIG_DIR "$CAGENTS_EVIDENCE_TASK/fixture/home/.claude"

here=$(cd -- "$(dirname -- "$0")/../.." && pwd)
evidence() { "${CAGENTS_EVIDENCE_TOOL:-$here/scripts/native-evidence}" "$@"; }
fixture=$CAGENTS_EVIDENCE_TASK/fixture
scene=$here/tests/fixtures/website-scene.py
project=$fixture/home/projects/acme-api

case "${1:-}" in
prepare)
    evidence seed --profile website --seed 4
    python3 -I "$scene" homes "$fixture"
    evidence save-seed
    ;;
board)
    python3 -I "$scene" board "$fixture"
    ;;
live)
    python3 -I "$scene" homes "$fixture"
    python3 -I "$scene" code "$fixture"
    python3 -I "$scene" board "$fixture"
    python3 -I "$scene" regression-turn "$fixture" "$project"
    work=$(evidence cli --json account link claude '~/claude-work' |
        jq -er '[.. | strings | select(startswith("claude/"))] | first')
    evidence cli account link claude '~/claude-side' >/dev/null
    channel=$(evidence cli --json channel spawn --repository "$project" \
        --title 'Fix the token refresh race' | jq -er '.data.channel.id // .data.id')
    evidence cli agent spawn --provider claude --model default --channel "$channel" \
        --repository "$project" \
        'Fix the token refresh race in the auth middleware, then run the focused tests.' >/dev/null
    evidence cli agent spawn --provider codex --channel "$channel" --repository "$project" \
        'Add a regression test for the refresh race.' >/dev/null
    # The editor's and the review's worktree, with the work account's chat.
    evidence cli agent spawn --provider claude --model default --account "$work" \
        --worktree "$project/.worktrees/feat-webhook-retries" \
        'Review the empty-cart case in src/api.rs.' >/dev/null
    printf '%s\n' "$channel"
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
    # Agent CLIs at work in terminal panes: a channel in billing-service where
    # Claude Code and Codex are busy side by side, and a channel in acme-api
    # whose Claude Code waits for permission to run a command. Each runs the
    # fixture's interactive CLI with its prompt, as a person starting one would.
    python3 -I "$scene" homes "$fixture"
    billing=$fixture/home/projects/billing-service
    terminal() { # directory, then the command
        local directory=$1
        shift
        evidence cli --json terminal spawn --cwd "$directory" -- "$@" | jq -er '.data.terminal.session.id'
    }
    channel=$(evidence cli --json channel spawn --repository "$billing" \
        --title 'Cut the invoice export'"'"'s memory' | jq -er '.data.channel.id // .data.id')
    claude=$(terminal "$billing" claude 'Profile the invoice export and cut its memory use.')
    codex=$(terminal "$billing" codex 'Add a test that exports 10k invoices and checks the CSV header and totals.')
    evidence cli channel move "$claude" --to "$channel" >/dev/null
    evidence cli channel move "$codex" --to "$channel" >/dev/null
    waiting=$(terminal "$project" claude 'Run the ignored webhook integration tests and fix what fails.')
    evidence cli channel move "$waiting" --new 'Fix the webhook tests' >/dev/null
    printf '%s\n' "$channel"
    ;;
*)
    sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//' >&2
    exit 2
    ;;
esac
