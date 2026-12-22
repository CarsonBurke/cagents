#!/bin/bash
# One long Claude turn shaped like the transcript in #6937, for native
# evidence of how a turn's activity reads: summarized thoughts between nearly
# every step, `cd PROJECT && …` commands, narration between stretches of work,
# a subagent and failed commands. Offline: the synthetic provider replays
# frames written by activity-timeline-scene/frames.py.
#
# Run on the build host with CAGENTS_EVIDENCE_TASK naming a native-evidence
# task, inside a ready session started WIDTH pixels wide (default 1200):
#
#   scripts/native-evidence start before --width 1200 --height 1100
#   tests/fixtures/activity-timeline-scene.sh
#   scripts/native-evidence stop
#
# It shoots, with the side's prefix as native-evidence does, in the dark
# theme, then, after relaunching the app, the light one, and then the dark
# one again:
#
#   activity-dark-live             the turn holding on a running command
#   activity-dark-finished         the answered turn, at its end
#   activity-dark-finished-top     the same turn from its prompt
#   activity-dark-failed-open      the first group that counts a failure, open
#   activity-light-finished, activity-light-finished-top
#   activity-light-followed        after a follow-up message is answered, at
#                                  the end: the first exchange's work folded
#   activity-dark-followed         the same, in the dark theme again
#   activity-dark-followed-open    the same, with that fold opened in place
#
# With READ_PREVIEW=1 a reader instead opens a row of the live group's
# preview, the "Planning the work" thought, scrolls a little above the end
# to read it, and the work ends while they do (#8723). It shoots only:
#
#   activity-dark-live-read        the opened row in the running preview
#   activity-dark-finished-read    the same place once the turn is answered
#
# and prints where the row's line was in each.
#
# With FOCUS_PREVIEW=1 the reader instead walks the keyboard back from the
# composer to the oldest row of the live preview; a newer step then joins the
# group, taking that row out of the preview, and then the agent answers
# (#8722). It shoots only:
#
#   activity-dark-live-focus        the keyboard on the running preview
#   activity-dark-step-focus        once a newer step has joined it
#   activity-dark-finished-focus    once the turn is answered
#
# and prints what the keyboard was on in each.
#
# With ACTIVITY_SCENE=steered it instead runs a shorter turn in the dark
# theme, which the reader steers from the composer (Ctrl+Enter) right after
# a word of narration, best in a viewport too short for the whole turn, such
# as 1200x600, and shoots:
#
#   activity-dark-steered-live     the steered turn holding on a running
#                                  command: the work before the steer, which
#                                  the agent is still at, stays in view
#   activity-dark-steered-finished the same turn answered, at its end
#   activity-dark-steered-followed the same turn from its start, once two
#                                  later messages have been answered and it
#                                  has been out of view
set -euo pipefail
. "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
require_fixture_home CLAUDE_CONFIG_DIR "$CAGENTS_EVIDENCE_TASK/fixture/home/.claude"

here=$(cd -- "$(dirname -- "$0")" && pwd)
evidence() { "${CAGENTS_EVIDENCE_TOOL:-$here/../../scripts/native-evidence}" "$@"; }
: "${CAGENTS_EVIDENCE_TASK:?name a native-evidence task}"
fixture=$CAGENTS_EVIDENCE_TASK/fixture
config=$fixture/home/.claude
title='Report charts'

width=${WIDTH:-1200}
label=dark

# Never create a provider directory except inside an existing evidence fixture.
[ -d "$fixture/bin" ] && [ -d "$fixture/home/project/.git" ] && [ -d "$config" ] || {
    printf '%s\n' 'activity-timeline-scene: start native-evidence first' >&2
    exit 2
}

shot() {
    evidence drive hover 1,1 >/dev/null
    sleep 1
    evidence shot "activity-$label-$1"
}

# Waits up to SECONDS for a COUNTth record whose name starts with NAME.
wait_recorded() {
    local found
    for _ in $(seq "$2"); do
        # Nothing recorded yet is no failure.
        found=$({ rg -o --no-filename "\"uuid\":\"$1" "$config/projects" 2>/dev/null || :; } | wc -l)
        if [ "$found" -ge "${3:-1}" ]; then return 0; fi
        sleep 1
    done
    printf 'activity-timeline-scene: %s never arrived\n' "$1" >&2
    return 1
}

# Where the first text run holding WORDS starts, as X,Y.
find_text() {
    evidence drive --json observe | /usr/bin/python3 -c '
import json, sys

def runs(node):
    if isinstance(node, dict):
        text = node.get("text")
        if isinstance(text, str) and sys.argv[1] in text and "x" in node and "y" in node:
            yield node
        for value in node.values():
            yield from runs(value)
    elif isinstance(node, list):
        for value in node:
            yield from runs(value)

found = sorted(runs(json.load(sys.stdin)), key=lambda run: run["y"])
if found:
    print(found[0]["x"] + 4, found[0]["y"] + 4, sep=",")
' "$1"
}

# Where the composer's placeholder reads that sending steers. Only the screen
# shows it, and reading that can miss the first letters.
steering_composer() {
    local at
    for _ in 1 2 3 4 5; do
        at=$(find_text 'er this turn')
        [ -z "$at" ] || { printf '%s\n' "$at"; return 0; }
        sleep 1
    done
    printf '%s\n' 'activity-timeline-scene: no steering composer' >&2
    return 1
}

open_channel() {
    local opened=false
    for _ in 1 2 3; do
        evidence drive key ctrl+shift+p >/dev/null
        for words in 'Search commands' 'Open settings'; do
            if evidence drive wait "$words" --timeout 3 >/dev/null 2>&1; then opened=true; fi
        done
        [ "$opened" = true ] && break
        evidence drive key Escape >/dev/null
        sleep 1
    done
    [ "$opened" = true ] || { printf '%s\n' 'activity-timeline-scene: command palette did not open' >&2; exit 1; }
    evidence drive type "# $title" >/dev/null
    evidence drive key Return >/dev/null
    sleep 2
}

# The app reads its theme only at startup: close the window, write the
# theme, and start the app again.
# Whether the app's window is mapped. Reading the screen can miss any one
# label over a busy transcript, so this asks for the window itself.
window_open() {
    evidence drive observe 2>/dev/null | grep -q '^window dev\.cagents'
}

relaunch() {
    # A click can land while the window is settling and do nothing; close
    # until the window is gone, since relaunch refuses an app still running.
    local closed=false
    for _ in 1 2 3; do
        evidence drive hover 1,1 >/dev/null
        evidence drive click "$((width - 33)),21" >/dev/null
        for _ in $(seq 8); do
            sleep 2
            if ! window_open; then
                closed=true
                break 2
            fi
        done
    done
    [ "$closed" = true ] || { printf '%s\n' 'activity-timeline-scene: the app window did not close' >&2; exit 1; }
    sleep 1
    evidence env sh -c 'set -e
        settings=$XDG_CONFIG_HOME/cagents-development/settings.toml
        mkdir -p "${settings%/*}"
        touch "$settings"
        sed -i "/^app_theme *=/d" "$settings"
        printf "app_theme = \"%s\"\n%s\n" "$1" "$(cat "$settings")" >"$settings"' sh "$1"
    # The last relaunch runs its app in the background and holds the relaunch
    # lock until that app has exited, a moment after its window went away.
    if [ -n "$relaunched" ]; then
        for _ in $(seq 30); do
            kill -0 "$relaunched" 2>/dev/null || break
            sleep 1
        done
        wait "$relaunched" 2>/dev/null || :
    fi
    local log=$CAGENTS_EVIDENCE_TASK/relaunch-$1.log
    for _ in 1 2 3; do
        evidence relaunch >"$log" 2>&1 &
        relaunched=$!
        # Wait for the window, then for its first frames.
        for _ in $(seq 60); do
            if window_open; then
                sleep 5
                return 0
            fi
            sleep 2
        done
        # Retry only a relaunch that gave up; one still starting has failed.
        kill -0 "$relaunched" 2>/dev/null && break
        sleep 2
    done
    printf 'activity-timeline-scene: the app did not relaunch:\n' >&2
    cat -- "$log" >&2
    evidence drive observe >&2 || :
    evidence shot "activity-$1-relaunch-failed" >&2 || :
    exit 1
}
relaunched=

scene=${ACTIVITY_SCENE:-timeline}
case $scene in
    timeline) frames_variant=() ;;
    steered) frames_variant=(--steered) ;;
    *)
        printf 'activity-timeline-scene: ACTIVITY_SCENE must be timeline or steered, not %s\n' "$scene" >&2
        exit 2
        ;;
esac

[ -z "${READ_PREVIEW:-}" ] || [ -z "${FOCUS_PREVIEW:-}" ] || {
    printf '%s\n' 'activity-timeline-scene: READ_PREVIEW runs alone' >&2
    exit 2
}
[ "$scene" = timeline ] || [ -z "${READ_PREVIEW:-}${FOCUS_PREVIEW:-}" ] || {
    printf '%s\n' 'activity-timeline-scene: READ_PREVIEW and FOCUS_PREVIEW need the timeline scene' >&2
    exit 2
}
relaunch dark
rm -f "$config"/fixture-release.activity-*
/usr/bin/python3 "$here/activity-timeline-scene/frames.py" "${frames_variant[@]}" ${FOCUS_PREVIEW:+--hold-answer} \
    "$config/fixture-frames.jsonl.next" "$fixture/home/project"
mv "$config/fixture-frames.jsonl.next" "$config/fixture-frames.jsonl"
evidence cli project open "$fixture/home/project" >/dev/null
channel=$(evidence cli --json channel spawn --repository "$fixture/home/project" --title "$title" |
    /usr/bin/python3 -c 'import json,sys; print(json.load(sys.stdin)["data"]["channel"]["id"])')
agent=$(evidence cli --json agent spawn --provider claude --model haiku --surface chat \
    --repository "$fixture/home/project" --channel "$channel" \
    --prompt 'Make charts available across all reports posted to Discord.' |
    /usr/bin/python3 -c 'import json,sys; print(json.load(sys.stdin)["data"]["agent"]["id"])')
open_channel

if [ "$scene" = steered ]; then
    # The turn pauses after its second word of narration (step 05), with no
    # step running; the reader steers it there.
    wait_recorded 'activity-steered-05-' 120
    sleep 2
    at=$(steering_composer)
    evidence drive click "$((${at%,*} + 30)),${at#*,}" >/dev/null
    evidence drive type 'Use the fonts the worker image already installs rather than bundling one.' >/dev/null
    evidence drive key ctrl+Return >/dev/null
    sleep 2
    # Sent, the words are in the transcript and the composer is empty again.
    if [ -z "$(find_text 'worker image already')" ] || ! steering_composer >/dev/null; then
        printf '%s\n' 'activity-timeline-scene: the steer was not sent' >&2
        exit 1
    fi
    touch "$config/fixture-release.activity-steer"
    # It takes the steer at its next step and goes on to hold on a running
    # `cargo check` (step 09).
    wait_recorded 'activity-steered-09-' 120
    sleep 3
    shot steered-live
    touch "$config/fixture-release.activity-hold"
    wait_recorded 'activity-steered-answer-' 120
    sleep 3
    shot steered-finished
    replies=0
    for words in 'Open a pull request for it.' 'Did that push the last commit too?'; do
        /usr/bin/python3 "$here/activity-timeline-scene/frames.py" --follow-up \
            "$config/fixture-frames.jsonl.next" "$fixture/home/project"
        mv "$config/fixture-frames.jsonl.next" "$config/fixture-frames.jsonl"
        evidence cli agent send "$agent" "$words" >/dev/null
        replies=$((replies + 1))
        wait_recorded 'activity-reply-answer-' 120 "$replies"
        sleep 3
        evidence drive scroll --at 400,300 v -- 60 >/dev/null
        sleep 1
    done
    evidence drive scroll --at 400,300 v -- -60 >/dev/null
    sleep 1
    shot steered-followed
    rm -f "$config/fixture-frames.jsonl" "$config"/fixture-release.activity-*
    exit 0
fi

# The turn holds on `cargo check` (step 32), the newest of five rows in its
# group, until released.
wait_recorded 'activity-32-' 120
sleep 3
shot live
if [ -n "${READ_PREVIEW:-}" ]; then
    read_row='Planning the work'
    at=$(find_text "$read_row")
    [ -n "$at" ] || { printf 'activity-timeline-scene: no "%s" row\n' "$read_row" >&2; exit 1; }
    evidence drive click "$at" >/dev/null
    sleep 1
    evidence drive scroll --at 400,400 v -- -1 >/dev/null
    sleep 1
    before=$(find_text "$read_row")
    shot live-read
    touch "$config/fixture-release.activity-hold"
    wait_recorded 'activity-answer-' 120
    sleep 3
    after=$(find_text "$read_row")
    shot finished-read
    printf 'activity-timeline-scene: the row read was at %s, and at %s once the turn was answered\n' \
        "$before" "${after:-nowhere on screen}"
    rm -f "$config/fixture-frames.jsonl" "$config/fixture-release.activity-hold"
    exit 0
fi
if [ -n "${FOCUS_PREVIEW:-}" ]; then
    # The control the keyboard is on, read from the app's accessibility tree.
    focused() {
        evidence nested /usr/bin/python3 "${CAGENTS_EVIDENCE_REAL_HOME:-$HOME}/.local/lib/niri-harness/share/a11y_probe.py" 4 |
            /usr/bin/python3 -c '
import json, sys
names = [node.get("text", "") for node in json.load(sys.stdin)["nodes"] if node.get("focused")]
print(" | ".join(names) or "(nothing)")'
    }
    report() {
        sleep 2
        printf 'activity-timeline-scene: %s: the keyboard is on %s\n' "$1" "$(focused)"
        evidence shot "activity-$label-$1-focus"
    }
    # From the composer, which has the keyboard, back to the line counting
    # the steps the preview leaves out, then on to the preview's oldest row,
    # which the next step takes out of it.
    evidence drive hover 1,1 >/dev/null
    reached=false
    for _ in $(seq 40); do
        evidence drive key shift+Tab >/dev/null
        sleep 0.3
        case $(focused) in
            *'earlier step'*) reached=true; break ;;
        esac
    done
    [ "$reached" = true ] || { printf '%s\n' 'activity-timeline-scene: the keyboard never reached the preview' >&2; exit 1; }
    evidence drive key Tab >/dev/null
    sleep 0.3
    report live
    touch "$config/fixture-release.activity-hold"
    wait_recorded 'activity-33-' 120
    report step
    touch "$config/fixture-release.activity-answer"
    wait_recorded 'activity-answer-' 120
    report finished
    rm -f "$config/fixture-frames.jsonl" "$config/fixture-release.activity-hold" \
        "$config/fixture-release.activity-answer"
    exit 0
fi
touch "$config/fixture-release.activity-hold"
wait_recorded 'activity-answer-' 120
sleep 3
shot finished
evidence drive scroll --at 400,400 v -- -60 >/dev/null
sleep 1
shot finished-top
# Open the first group whose line counts a failure, as a reader checking
# what went wrong would.
at=$(find_text failed)
if [ -n "$at" ]; then
    evidence drive click "$at" >/dev/null
    sleep 1
    # Bring the opened group's steps into view below its line.
    evidence drive scroll --at 400,400 v -- 4 >/dev/null
    sleep 1
    shot failed-open
    # Close it again, so what follows shows the turn as it was left.
    evidence drive scroll --at 400,400 v -- -4 >/dev/null
    sleep 1
    evidence drive click "$at" >/dev/null
    sleep 1
else
    printf '%s\n' 'activity-timeline-scene: no group says it failed' >&2
fi

label=light
relaunch light
# The app reopens the conversation it showed, at its end.
sleep 3
shot finished
evidence drive scroll --at 400,400 v -- -60 >/dev/null
sleep 1
shot finished-top

# The reader asks for a little more; once that is answered, the first
# exchange's work is behind a later message.
/usr/bin/python3 "$here/activity-timeline-scene/frames.py" --follow-up "$config/fixture-frames.jsonl.next" "$fixture/home/project"
mv "$config/fixture-frames.jsonl.next" "$config/fixture-frames.jsonl"
evidence cli agent send "$agent" 'Open a pull request for it.' >/dev/null
wait_recorded 'activity-reply-answer-' 120
sleep 3
evidence drive scroll --at 400,400 v -- 60 >/dev/null
sleep 1
shot followed
rm -f "$config/fixture-frames.jsonl" "$config/fixture-release.activity-hold"

label=dark
relaunch dark
sleep 3
shot followed
at=$(find_text 'Worked for')
if [ -n "$at" ]; then
    evidence drive click "$at" >/dev/null
    sleep 1
    shot followed-open
else
    printf '%s\n' 'activity-timeline-scene: no exchange is folded' >&2
fi
