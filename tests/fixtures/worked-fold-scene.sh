#!/bin/bash
# Three short Claude turns, for native evidence of how a finished exchange
# folds under its "Worked for" line (#6937, #8732): the first fixes a test
# with narration and commands, the second starts a helper in the background
# that is still working when it answers, and the third answers a small
# follow-up. Offline: the synthetic provider replays frames written by
# worked-fold-scene/frames.py.
#
# Run on the build host with CAGENTS_EVIDENCE_TASK naming a native-evidence
# task, inside a ready session:
#
#   scripts/native-evidence start before --width 1200 --height 1100
#   tests/fixtures/worked-fold-scene.sh
#   scripts/native-evidence stop
#
# It shoots, with the side's prefix as native-evidence does:
#
#   worked-helper      all three answered, from the top: the first exchange
#                      folded, and the second, whose helper is still working
#   worked-find        Find on words under the first exchange's fold
#   worked-find-closed the same, once Find is closed again
#
# With `reading` (tests/fixtures/worked-fold-scene.sh reading), in a viewport
# too short for a whole exchange, such as 1200x600, the conversation is a long
# one, READING_EXCHANGES (12 unless set) more exchanges like the first before
# the one that starts the helper. The reader scrolls back and stays there
# while the conversation goes on below. After each thing that happens it
# prints which rows of the transcript's pixels differ from the picture before
# it, if any. It shoots:
#
#   worked-reading           scrolled into the work of the exchange with the
#                            helper, which is still working
#   worked-reading-finished  the same moment, once the helper has finished
#   worked-reading-last      scrolled into the work of the newest exchange, a
#                            turn the reader steered from the composer
#   worked-reading-working   the same moment, while the agent works on a
#                            message sent from elsewhere
#   worked-reading-followed  and once it has answered that message
#   worked-reading-below     at the end of the steered exchange's answer, with
#                            the work above it out of view
#   worked-reading-below-working, worked-reading-below-followed
#                            the same moment, as another message is worked on
#                            and answered
#   worked-reading-steered   back at the start of the steered exchange, out of
#                            view since before that message
#   worked-reading-moved-on  back at the exchange with the helper after all
#                            of it
set -euo pipefail
. "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
require_fixture_home CLAUDE_CONFIG_DIR "$CAGENTS_EVIDENCE_TASK/fixture/home/.claude"
mode=${1:-}
case $mode in
    '' | reading) ;;
    *)
        printf 'worked-fold-scene: unknown mode %s\n' "$mode" >&2
        exit 2
        ;;
esac

here=$(cd -- "$(dirname -- "$0")" && pwd)
evidence() { "${CAGENTS_EVIDENCE_TOOL:-$here/../../scripts/native-evidence}" "$@"; }
: "${CAGENTS_EVIDENCE_TASK:?name a native-evidence task}"
fixture=$CAGENTS_EVIDENCE_TASK/fixture
config=$fixture/home/.claude
title='Flaky timer'

# Never create a provider directory except inside an existing evidence fixture.
[ -d "$fixture/bin" ] && [ -d "$fixture/home/project/.git" ] && [ -d "$config" ] || {
    printf '%s\n' 'worked-fold-scene: start native-evidence first' >&2
    exit 2
}

# Shoots NAME, keeping where the file is for `unmoved`, which compares every
# pixel.
declare -A shots=()
shot() {
    evidence drive hover 1,1 >/dev/null
    sleep 1
    shots[$1]=$(evidence shot "worked-$1" --lossless)
    printf '%s\n' "${shots[$1]}"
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
    printf 'worked-fold-scene: %s never arrived\n' "$1" >&2
    return 1
}

# Replays TURN's frames for the next message, sent with WORDS (or, for the
# first, the agent spawned with them). Any further arguments go to frames.py.
declare -A sent=()
begin() {
    sent[$1]=$((${sent[$1]:-0} + 1))
    /usr/bin/python3 "$here/worked-fold-scene/frames.py" "$1" "$config/fixture-frames.jsonl.next" "${@:3}"
    mv "$config/fixture-frames.jsonl.next" "$config/fixture-frames.jsonl"
    if [ -z "${agent:-}" ]; then
        agent=$(evidence cli --json agent spawn --provider claude --model haiku --surface chat \
            --repository "$fixture/home/project" --channel "$channel" --prompt "$2" |
            /usr/bin/python3 -c 'import json,sys; print(json.load(sys.stdin)["data"]["agent"]["id"])')
    else
        evidence cli agent send "$agent" "$2" >/dev/null
    fi
}

answered() {
    wait_recorded "worked-$1-answer-" 60 "${sent[$1]}"
    sleep 2
}

# As `begin`, and waits for the turn's answer.
turn() {
    begin "$@"
    answered "$1"
}

# Where the first line reading WORDS starts in the transcript or composer, as
# X,Y, or nothing. The app also names rows scrolled out of view.
find_text() {
    evidence drive --json observe | /usr/bin/python3 -c '
import json, sys
words = sys.argv[1]
runs = [run for run in json.load(sys.stdin)["runs"]
        if words in run["text"] and run["x"] > 262 and 45 <= run["y"] < 540]
if runs:
    first = min(runs, key=lambda run: run["y"])
    print("%d,%d" % (round(first["x"]), round(first["y"])))' "$1"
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
    printf '%s\n' 'worked-fold-scene: no steering composer' >&2
    return 1
}

# Steers the turn under way with WORDS from the composer, as a reader does.
steer() {
    local at
    at=$(steering_composer)
    evidence drive click "$((${at%,*} + 30)),$((${at#*,} + 4))" >/dev/null
    evidence drive type "$1" >/dev/null
    evidence drive key ctrl+Return >/dev/null
    sleep 2
    # Sent, the words wait above the composer for the turn's next step, and it
    # is empty again. Reading them there can miss the first word's letters too.
    if [ -z "$(find_text "${1#* }")" ] || ! steering_composer >/dev/null; then
        printf '%s\n' 'worked-fold-scene: the steer was not sent' >&2
        return 1
    fi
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
    [ "$opened" = true ] || { printf '%s\n' 'worked-fold-scene: command palette did not open' >&2; exit 1; }
    evidence drive type "# $title" >/dev/null
    evidence drive key Return >/dev/null
    sleep 2
}

evidence cli project open "$fixture/home/project" >/dev/null
channel=$(evidence cli --json channel spawn --repository "$fixture/home/project" --title "$title" |
    /usr/bin/python3 -c 'import json,sys; print(json.load(sys.stdin)["data"]["channel"]["id"])')
agent=
turn fix 'The timer test is flaky; fix it.'
open_channel
if [ "$mode" = reading ]; then
    for _ in $(seq "${READING_EXCHANGES:-12}"); do turn fix 'It flaked again; look once more.'; done
fi
turn survey 'Check whether other suites have the same race.'
if [ "$mode" = reading ]; then
    turn changelog 'Thanks. Add it to the changelog.' --helper-finishes survey-done
else
    turn changelog 'Thanks. Add it to the changelog.'
fi
rm -f "$config/fixture-frames.jsonl"

# The vertical place of the first line on screen reading WORDS, or nothing.
place() {
    local at
    at=$(find_text "$1")
    printf '%s' "${at#*,}"
}

# Scrolls back until the line reading WORDS is clear of the top edge. It
# scrolls before it first looks: a reader still at the end follows what
# arrives rather than keeping their place.
back_to() {
    local at
    for _ in $(seq 60); do
        evidence drive scroll --at 540,300 v -- -1 >/dev/null
        sleep 0.3
        at=$(place "$1")
        if [ -n "$at" ] && [ "$at" -gt 90 ]; then
            sleep 1
            return 0
        fi
    done
    printf 'worked-fold-scene: never came back to "%s"\n' "$1" >&2
    return 1
}

# Shoots NAME, and says which rows of the transcript differ from the shot
# BEFORE. A message arriving below the reader can show in the last of them;
# nothing above it should. How long ago a turn finished is also text there.
unmoved() {
    shot "$1"
    # Between the sidebar and the scrollbar, and from below the window's header
    # to the button that says there is new activity further down.
    magick "${shots[$2]}" "${shots[$1]}" -crop 530x410+270+45 +repage \
        -compose difference -composite -colorspace gray -threshold 3% \
        -scale '1x!' -depth 8 gray:- |
        /usr/bin/python3 -c '
import sys
rows = [45 + y for y, value in enumerate(sys.stdin.buffer.read()) if value]
ranges = []
for y in rows:
    if ranges and y - ranges[-1][1] <= 8:
        ranges[-1][1] = y
    else:
        ranges.append([y, y])
print("worked-fold-scene: %s: since %s, %s" % (*sys.argv[1:], "rows " + ", ".join(
    "%d-%d" % tuple(r) for r in ranges) + " differ" if ranges else "nothing differs"))' "$1" "$2"
}

# To the end of the conversation.
to_end() {
    evidence drive scroll --at 540,300 v -- 60 >/dev/null
    sleep 1
}

# Sends TURN from elsewhere with WORDS while the reader is where the shot
# FROM shows, and shoots NAME-working and NAME-followed.
message_arrives() {
    begin "$1" "$2"
    wait_recorded "worked-$1-00-" 60
    sleep 2
    unmoved "$4-working" "$3"
    touch "$config/fixture-release.worked-$1"
    answered "$1"
    rm -f "$config/fixture-frames.jsonl"
    unmoved "$4-followed" "$3"
}

if [ "$mode" = reading ]; then
    # Into the exchange's narration, above its helper's row: the reader is in
    # the middle of its work.
    to_end
    back_to 'Starting a helper'
    shot reading
    touch "$config/fixture-release.survey-done"
    sleep 3
    unmoved reading-finished reading

    # From the end, the reader sends one more message and steers it while it
    # works.
    to_end
    rm -f "$config"/fixture-release.worked-*
    begin thanks 'Thanks! Is anything left?'
    wait_recorded 'worked-thanks-03-' 60
    sleep 2
    steer 'Check the nightly job too.'
    touch "$config/fixture-release.worked-steer"
    answered thanks

    # They scroll back a little, into its work, and a message arrives that
    # they didn't send from here.
    back_to 'Looking at the nightly job'
    shot reading-last
    message_arrives release 'Put it in the release notes too.' reading-last reading

    # Now they read the end of the steered exchange's answer. Its work, just
    # above, is out of view when the next message arrives, so that may fold.
    to_end
    back_to 'If the test flakes again'
    if [ -n "$(place 'To recap')" ]; then
        printf '%s\n' 'worked-fold-scene: the steered work is still in view' >&2
        exit 1
    fi
    shot reading-below
    message_arrives credits 'Do the notes credit anyone?' reading-below reading-below

    back_to 'Is anything left'
    shot reading-steered
    back_to 'Check whether other suites'
    shot reading-moved-on
    exit 0
fi

evidence drive scroll --at 400,400 v -- -60 >/dev/null
sleep 1

shot helper

# Find words only the first exchange's folded narration holds, then close it
# as a reader who found what they were looking for would.
evidence drive click 'Fixed: the reader now waits' >/dev/null
evidence drive key ctrl+f >/dev/null
sleep 1
evidence drive type 'schedules its timers' >/dev/null
evidence drive key Return >/dev/null
sleep 2
shot find
evidence drive key Escape >/dev/null
sleep 2
shot find-closed
