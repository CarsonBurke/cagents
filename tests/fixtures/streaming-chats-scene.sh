#!/bin/bash
# Eight Claude chats that stream at once, three of them side by side, for
# measuring how the window holds up while many agents work. Each opens on a
# long finished history, then keeps answering for about ten minutes: a message
# streamed in deltas, a command, a pause, and again. Offline: the synthetic
# provider replays frames written by streaming-chats-scene/frames.py.
#
# Run on the build host with CAGENTS_EVIDENCE_TASK naming a native-evidence
# task whose seed has channels, such as `seed --profile realistic`, inside a
# ready session:
#
#   scripts/native-evidence start before --ui-trace --width 1600 --height 1000
#   tests/fixtures/streaming-chats-scene.sh start [PROJECT]
#   tests/fixtures/streaming-chats-scene.sh measure before
#   scripts/native-evidence stop
#   python3 -I tests/fixtures/streaming-chats-scene/summary.py \
#       "$CAGENTS_EVIDENCE_TASK/logs/ui-before.log"
#
# `start` spawns the chats in PROJECT, the fixture's own project by default:
# three in the channel "Streams together", each a third of its strip, and one
# in each of "Stream 4" to "Stream 8". The daemon runs at most eight unsettled
# runs for one caller, which these fill. `measure` watches, switches channels,
# scrolls a long transcript and types, for a few minutes, and marks each in the
# side's UI log. Only switching runs with a screen reader's accessibility tree,
# which finding a channel by its label needs. The summary reports each mark's UI
# thread CPU, frames a second, longest steps and key latency.
set -euo pipefail
. "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
require_fixture_home CLAUDE_CONFIG_DIR "$CAGENTS_EVIDENCE_TASK/fixture/home/.claude"

here=$(cd -- "$(dirname -- "$0")" && pwd)
evidence() { "${CAGENTS_EVIDENCE_TOOL:-$here/../../scripts/native-evidence}" "$@"; }
: "${CAGENTS_EVIDENCE_TASK:?name a native-evidence task}"
fixture=$CAGENTS_EVIDENCE_TASK/fixture
config=$fixture/home/.claude
together='Streams together'

# Never create a provider directory except inside an existing evidence fixture.
[ -d "$fixture/bin" ] || {
    printf '%s\n' 'streaming-chats-scene: start native-evidence first' >&2
    exit 2
}

channel() {
    evidence cli --json channel spawn --repository "$project" --title "$1" |
        /usr/bin/python3 -I -c 'import json,sys; print(json.load(sys.stdin)["data"]["channel"]["id"])'
}

# Waits until COUNT turns have taken their frames.
wait_taken() {
    for _ in $(seq 60); do
        if [ "$(grep -c '"frames"' "$config/fixture-turns.jsonl")" -ge "$1" ]; then return 0; fi
        sleep 1
    done
    printf 'streaming-chats-scene: chat %s never started\n' "$1" >&2
    return 1
}

# Waits until COUNT chats have finished a streamed message.
wait_streaming() {
    local streaming=0
    for _ in $(seq 180); do
        streaming=$(find "$config/projects" -name '*.jsonl' -newer "$config/fixture-stream-reply" \
            -exec grep -lE '"uuid": ?"streamed-' {} + 2>/dev/null | wc -l) || true
        if [ "$streaming" -ge "$1" ]; then return 0; fi
        sleep 1
    done
    printf 'streaming-chats-scene: only %s of %s chats stream\n' "$streaming" "$1" >&2
    return 1
}

cmd_start() {
    local shared placed n
    project=${1:-$fixture/home/project}
    mkdir -p "$config"
    : >"$config/fixture-turns.jsonl"
    printf '0.03\n24\n' >"$config/fixture-stream-reply"
    evidence cli project open "$project" >/dev/null
    shared=$(channel "$together")
    for n in 1 2 3 4 5 6 7 8; do
        /usr/bin/python3 -I "$here/streaming-chats-scene/frames.py" "$n" "$config/fixture-frames.jsonl"
        placed=$shared
        [ "$n" -le 3 ] || placed=$(channel "Stream $n")
        evidence cli agent spawn --provider claude --model haiku --surface chat \
            --repository "$project" --channel "$placed" --name "stream-$n" \
            "Work through part $n" >/dev/null
        wait_taken "$n"
    done
    for n in 1 2 3; do
        evidence cli pane width 1/3 --pane "stream-$n" >/dev/null
    done
    wait_streaming 8
    show_project
    channels_listed
    open "$together"
    together_shown
}

# The seeded projects fill the sidebar; the scene's own is at its end.
show_project() {
    evidence drive scroll --at 130,600 v -- 400 >/dev/null
    sleep 1
}
open() { evidence drive click "Open channel $1" >/dev/null; }
# Whether the three chats side by side are on screen, or have left it with
# `--gone`. Clicking a row that is scrolled away does nothing, and would
# measure whatever was open before. The first chat's tab has the channel's
# name, so this looks for the second's.
together_shown() {
    evidence drive wait stream-2 "$@" --timeout 10 >/dev/null || {
        printf '%s\n' 'streaming-chats-scene: the channel did not open' >&2
        evidence shot not-opened >/dev/null
        return 1
    }
}
# The session says a screen reader runs, so that `drive` can find labels. The
# window then builds its accessibility tree each time it draws, which few
# people's does, so what needs no label is measured with this `false`.
screen_reader() {
    evidence nested gdbus call --session --dest org.a11y.Bus --object-path /org/a11y/bus \
        --method org.freedesktop.DBus.Properties.Set \
        org.a11y.Status ScreenReaderEnabled "<$1>" >/dev/null
}
# The tree is built some frames after a screen reader starts, and a click looks
# for its label once.
channels_listed() { evidence drive wait "Open channel $together" --timeout 10 >/dev/null; }
rest() {
    evidence drive hover 1,1 >/dev/null
    sleep "$1"
}

# The process ID of the UI this fixture's home belongs to, whose main thread
# has the same one.
ui_process() {
    local pid
    for pid in $(pgrep -f '/cagents-ui$'); do
        if tr '\0' '\n' 2>/dev/null <"/proc/$pid/environ" | grep -qxF "HOME=$fixture/home"; then
            printf '%s\n' "$pid"
            return
        fi
    done
    printf '%s\n' 'streaming-chats-scene: no cagents-ui runs on this fixture' >&2
    return 1
}

cmd_measure() {
    local log=$CAGENTS_EVIDENCE_TASK/logs/ui-$1.log n ui cpu began
    [ -f "$log" ] || {
        printf 'streaming-chats-scene: no UI log for side %s\n' "$1" >&2
        exit 2
    }
    ui=$(ui_process)
    # The traced phases leave out the shell's presentation, so each mark also
    # records the time and the UI thread's CPU time so far, in nanoseconds.
    mark() {
        read -r cpu _ <"/proc/$ui/task/$ui/schedstat"
        printf '== mark %s %s %s\n' "$1" "${EPOCHREALTIME/./}000" "$cpu" >>"$log"
        began=$SECONDS
    }
    # Whether the mark still needs time: its first five-second report covers
    # the step before it, so the summary needs a few more after that one.
    short() { [ $((SECONDS - began)) -lt 20 ]; }
    # A run that failed may have left it off.
    screen_reader true
    show_project
    channels_listed
    open "$together"
    together_shown
    evidence shot streams-together
    screen_reader false
    rest 6
    mark watch-three
    rest 21
    mark switch
    screen_reader true
    channels_listed
    while short; do
        for n in 4 5 6 7 8; do
            open "Stream $n"
            sleep 2
        done
    done
    together_shown --gone
    evidence shot streams-switched
    screen_reader false
    mark watch-one
    rest 21
    # Ends the phase, so that what finds the channel isn't measured.
    mark return
    screen_reader true
    channels_listed
    open "$together"
    together_shown
    screen_reader false
    rest 6
    mark scroll
    while short; do
        for n in 10 10 10 10 10 10 -10 -10 -10 -10 -10 -10; do
            evidence drive scroll --at 700,450 v -- "$n" >/dev/null
        done
    done
    # Reading back, away from the newest message.
    evidence drive scroll --at 700,450 v -- -20 >/dev/null
    evidence shot streams-scrolled
    mark scrolled
    rest 21
    # The first chat's composer.
    evidence drive click 480,930 >/dev/null
    sleep 1
    mark type
    # `drive key` leaves 120 ms between keys, a quick typist's pace. `drive
    # type` sends a phrase at once, which then waits for a single frame, so its
    # keys say no more than one of them would.
    while short; do
        for n in please check how the reader handles a cut frame; do
            evidence drive key $(sed 's/./& /g' <<<"$n") space >/dev/null
        done
    done
    mark end
    screen_reader true
    evidence shot streams-typed
}

case ${1:-} in
    start) cmd_start "${@:2}" ;;
    measure) cmd_measure "${2:?name the side the session runs}" ;;
    *)
        printf '%s\n' 'usage: streaming-chats-scene.sh start [PROJECT] | measure SIDE' >&2
        exit 2
        ;;
esac
