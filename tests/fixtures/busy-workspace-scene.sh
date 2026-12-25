#!/bin/bash
# A day's work, for measuring how long the app takes to do things: thirty
# Claude chats in ten channels of five projects, one in each project long, five
# of them still streaming, and one project with a large uncommitted change.
# Offline: the synthetic provider replays streaming-chats-scene/frames.py.
#
# Run on the build host with CAGENTS_EVIDENCE_TASK naming a native-evidence
# task, inside a ready session. `seed --profile realistic` first adds a long
# lived installation's saved projects, channels and conversations.
#
#   scripts/native-evidence start before --ui-trace --width 1600 --height 1000 --limit 1800
#   tests/fixtures/busy-workspace-scene.sh finished      # the 25 chats at rest
#   tests/fixtures/busy-workspace-scene.sh idle before 60
#   tests/fixtures/busy-workspace-scene.sh streaming     # the five at work
#   tests/fixtures/busy-workspace-scene.sh launch before 5
#   tests/fixtures/busy-workspace-scene.sh open before
#   tests/fixtures/busy-workspace-scene.sh quick-chat before
#   tests/fixtures/busy-workspace-scene.sh memory before 15
#   scripts/native-evidence stop
#   python3 -I tests/fixtures/busy-workspace-scene/summary.py "$CAGENTS_EVIDENCE_TASK/logs" before
#
# `launch` closes the window and opens it again on the running chats. `open`
# goes between the long chats, opens the large change and opens the command
# palette, eight times each; `comparison` does only the large change.
# `quick-chat` opens the box for a new chat over a long chat eight times and
# types in it, then as often with a picture on the clipboard: its parts time
# the shortcut and the letter after it. `idle`
# needs the chats at rest: it counts what the daemon does by itself. `memory`
# samples the window and the daemon once a minute for that many minutes while
# it goes from channel to channel.
set -euo pipefail
. "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
require_fixture_home CLAUDE_CONFIG_DIR "$CAGENTS_EVIDENCE_TASK/fixture/home/.claude"

here=$(cd -- "$(dirname -- "$0")" && pwd)
evidence() { "${CAGENTS_EVIDENCE_TOOL:-$here/../../scripts/native-evidence}" "$@"; }
: "${CAGENTS_EVIDENCE_TASK:?name a native-evidence task}"
fixture=$CAGENTS_EVIDENCE_TASK/fixture
config=$fixture/home/.claude
projects=$fixture/projects
runtime=$CAGENTS_EVIDENCE_TASK/rt
names=(harbor lantern meadow quarry willow)
changed=rate_table.rs

[ -d "$fixture/bin" ] || {
    printf '%s\n' 'busy-workspace-scene: start native-evidence first' >&2
    exit 2
}

# A project's repository; the first one's working copy has a large change.
project() {
    evidence env sh -c '
        set -e
        export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
        git init --quiet --initial-branch=main "$1"
        cd "$1"
        mkdir src
        awk "BEGIN { for (n = 1; n <= 6000; n++) printf \"pub const RATE_%d: (u32, &str) = (%d, \\\"row %d of the table\\\");\\n\", n, n * 7, n }" >"src/$2"
        for n in $(seq 40); do printf "pub fn step_%s() -> u32 {\n    %s\n}\n" "$n" "$n" >"src/step_$n.rs"; done
        git add -A
        git -c user.name=Fixture -c user.email=fixture@example.invalid commit --quiet -m "Initial commit"
        [ "$3" = changed ] || exit 0
        awk "NR % 5 == 0 { sub(/row/, \"line\") } NR % 40 == 0 { print \"// Checked against the supplier.\" } { print }" "src/$2" >"src/$2.new"
        mv "src/$2.new" "src/$2"
    ' sh "$projects/$1" "$changed" "$2"
    evidence cli project open "$projects/$1" >/dev/null
}

channel() {
    evidence cli --json channel spawn --repository "$projects/$1" --title "$2" |
        jq -er '.data.channel.id'
}

taken() { grep -c '"event":"frames"' "$config/fixture-turns.jsonl" 2>/dev/null || :; }

# chat SEED PROJECT CHANNEL NAME FRAMES-OPTION...
chat() {
    local seed=$1 project=$2 channel=$3 name=$4 before
    shift 4
    before=$(taken)
    /usr/bin/python3 -I "$here/streaming-chats-scene/frames.py" "$@" "$seed" "$config/fixture-frames.jsonl"
    # The daemon runs at most eight unsettled runs for one caller.
    for _ in $(seq 240); do
        evidence cli --json agent spawn --provider claude --model haiku --surface chat \
            --repository "$projects/$project" --channel "$channel" --name "$name" \
            --prompt "Work through $name" >"$config/scene-spawned.json" 2>&1 && break
        grep -q '"queue_full"' "$config/scene-spawned.json" || {
            cat "$config/scene-spawned.json" >&2
            return 1
        }
        sleep 0.5
    done
    # The turn takes its frames as it begins; the next chat's may then replace them.
    for _ in $(seq 120); do
        [ "$(taken)" -gt "$before" ] && return
        sleep 0.25
    done
    printf 'busy-workspace-scene: %s never started\n' "$name" >&2
    return 1
}

cmd_finished() {
    local n name long rest seed=0
    mkdir -p "$config" "$projects"
    : >>"$config/fixture-turns.jsonl"
    # Every chat stays running, as an ordinary day's do.
    evidence cli chat capacity set 64 >/dev/null
    for n in "${!names[@]}"; do
        name=${names[n]}
        project "$name" "$([ "$n" = 0 ] && echo changed || echo clean)"
        long=$(channel "$name" "Plan the $name")
        rest=$(channel "$name" "Build the $name")
        printf '%s\n' "$rest" >"$config/scene-channel-$name"
        chat $((++seed)) "$name" "$long" "$name-long" --finished --history 400
        chat $((++seed)) "$name" "$rest" "$name-a" --finished --history 60
        chat $((++seed)) "$name" "$rest" "$name-b" --finished --history 60
        chat $((++seed)) "$name" "$long" "$name-c" --finished --history 90
        chat $((++seed)) "$name" "$long" "$name-d" --finished --history 30
    done
    # Until the last turn has ended.
    for _ in $(seq 240); do
        [ "$(grep -rlF '"uuid":"history-399-' "$config/projects" | wc -l)" -ge 5 ] && break
        sleep 1
    done
    sleep 20
}

cmd_streaming() {
    local n
    printf '0.03\n24\n' >"$config/fixture-stream-reply"
    for n in "${!names[@]}"; do
        # Long enough for the longest session.
        chat $((100 + n)) "${names[n]}" "$(cat "$config/scene-channel-${names[n]}")" \
            "${names[n]}-now" --history 60 --cycles 1200
    done
    sleep 20
}

# The seeded projects fill the sidebar; the scene's own are at its end.
show_projects() {
    evidence drive scroll --at 130,600 v -- 400 >/dev/null
    sleep 1
}
open_channel() { evidence drive click "Open channel $1" >/dev/null; }
# Clicking a row that is scrolled away does nothing, and would time nothing.
in_view() {
    evidence drive wait "$1" --timeout 10 >/dev/null || {
        printf 'busy-workspace-scene: %s did not open\n' "$1" >&2
        evidence shot not-opened >/dev/null
        return 1
    }
}
rest() {
    evidence drive hover 1,1 >/dev/null
    sleep "$1"
}

log() { printf '%s\n' "$CAGENTS_EVIDENCE_TASK/logs/ui-$1.log"; }
mark() { printf '== mark %s\n' "$2" >>"$(log "$1")"; }

# running PROGRAM: the process ID of this session's PROGRAM.
running() {
    local pid
    # The window's main thread renames itself, so go by the executable.
    for pid in $(pgrep -f "/dev-runtime/$1( |\$)"); do
        [ "$(basename -- "$(readlink "/proc/$pid/exe" 2>/dev/null)")" = "$1" ] || continue
        if tr '\0' '\n' 2>/dev/null <"/proc/$pid/environ" | grep -qxF "XDG_RUNTIME_DIR=$runtime"; then
            printf '%s\n' "$pid"
            return
        fi
    done
    printf 'busy-workspace-scene: no %s runs in this session\n' "$1" >&2
    return 1
}

cmd_launch() {
    local side=$1 times=$2 n
    for ((n = 1; n <= times; n++)); do
        # The close button, at the window's top right.
        evidence drive click "$((${SCENE_WIDTH:-1600} - 33)),21" >/dev/null
        evidence drive wait Projects --gone --timeout 30 >/dev/null
        sleep 3
        mark "$side" "launch"
        evidence relaunch >/dev/null 2>&1 &
        evidence drive wait Projects --timeout 90 >/dev/null
        sleep 12
    done
    mark "$side" end
}

cmd_open() {
    local side=$1 n name
    show_projects
    open_channel "Build the ${names[4]}"
    in_view "${names[4]}-now"
    rest 3
    mark "$side" long-chat
    for n in 1 2; do
        for name in "${names[@]}"; do
            open_channel "Plan the $name"
            rest 2
        done
    done
    in_view "${names[4]}-c"
    evidence shot long-chat >/dev/null
    open_channel "Plan the ${names[0]}"
    rest 2
    mark "$side" palette
    for n in $(seq 8); do
        evidence drive key ctrl+shift+p >/dev/null
        sleep 1
        [ "$n" != 1 ] || evidence shot palette >/dev/null
        evidence drive key Escape >/dev/null
        sleep 1
    done
    cmd_comparison "$side"
}

# Opens the large change eight times.
cmd_comparison() {
    local side=$1 n
    show_projects
    open_channel "Plan the ${names[0]}"
    rest 2
    mark "$side" comparison
    for n in $(seq 8); do
        # The button beside the changes of the pane on the right; both panes
        # have one, so a name can't pick it.
        evidence drive click 1569,141 >/dev/null
        sleep 3
        [ "$n" != 1 ] || evidence shot comparison >/dev/null
        evidence drive key ctrl+w >/dev/null
        sleep 1.5
    done
    mark "$side" end
}

# Opens the new-chat box over a long chat, types a letter and closes it: with
# nothing on the clipboard, then with a new picture there each time.
cmd_quick_chat() {
    local side=$1 part n
    show_projects
    open_channel "Plan the ${names[0]}"
    rest 3
    evidence nested wl-copy --clear || true
    for part in quick-chat quick-chat-picture; do
        for n in $(seq 8); do
            [ "$part" = quick-chat ] || copy_picture "$n"
            mark "$side" "$part-shown"
            evidence drive key ctrl+shift+a >/dev/null
            mark "$side" "$part-letter"
            evidence drive type x >/dev/null
            sleep 1
            mark "$side" end
            [ "$n" != 2 ] || evidence shot "$part" >/dev/null
            evidence drive key BackSpace Escape >/dev/null
            sleep 1
        done
    done
}

# Puts a screenshot-sized picture on the clipboard, another for each number.
copy_picture() {
    evidence nested sh -c '
        magick -size 1920x1080 "gradient:hsl($(($1 * 40)),60%,45%)-white" "$XDG_RUNTIME_DIR/picture.png"
        wl-copy --type image/png <"$XDG_RUNTIME_DIR/picture.png" >/dev/null 2>&1
    ' sh "$1"
}

# What the daemon does by itself: threads' wakeups, then every read, file
# opened and program started.
cmd_idle() {
    local side=$1 seconds=$2 daemon out=$CAGENTS_EVIDENCE_TASK/logs/idle-$1
    daemon=$(running cagentsd)
    rest 30
    "$here/../../scripts/measure-idle-wakeups" --pattern cagentsd \
        --environ "XDG_RUNTIME_DIR=$runtime" --seconds "$seconds" >"$out-wakeups.txt"
    timeout -s INT "$seconds" strace -f -qq -tt -y -s 200 \
        -e trace=execve,read,pread64,readv,openat,statx,newfstatat,getdents64,recvmsg,recvfrom \
        -o "$out-calls.txt" -p "$daemon" || :
}

cmd_memory() {
    local side=$1 minutes=$2 out=$CAGENTS_EVIDENCE_TASK/logs/memory-$1.tsv minute program n=0
    show_projects
    open_channel "Build the ${names[4]}"
    in_view "${names[4]}-now"
    for ((minute = 0; minute <= minutes; minute++)); do
        for program in cagents-ui cagentsd; do
            awk -v minute="$minute" -v program="$program" '
                /^(Rss|Pss|Private_Dirty|Anonymous|Swap):/ { value[$1] = $2 }
                END { printf "%s\t%s\t%d\t%d\t%d\t%d\n", minute, program, value["Rss:"], value["Pss:"], value["Anonymous:"], value["Swap:"] }
            ' "/proc/$(running "$program")/smaps_rollup" >>"$out"
        done
        [ "$minute" != "$minutes" ] || break
        local until=$((SECONDS + 60))
        while [ "$SECONDS" -lt "$until" ]; do
            open_channel "$([ $((n % 2)) = 0 ] && echo Plan || echo Build) the ${names[n / 2 % 5]}"
            n=$((n + 1))
            sleep 8
        done
    done
}

case ${1:-} in
    finished) cmd_finished ;;
    streaming) cmd_streaming ;;
    launch) cmd_launch "${2:?name the side}" "${3:-5}" ;;
    open) cmd_open "${2:?name the side}" ;;
    comparison) cmd_comparison "${2:?name the side}" ;;
    quick-chat) cmd_quick_chat "${2:?name the side}" ;;
    idle) cmd_idle "${2:?name the side}" "${3:-60}" ;;
    memory) cmd_memory "${2:?name the side}" "${3:?minutes}" ;;
    *) sed -n '2,/^set /{/^#/p}' "$0" >&2; exit 2 ;;
esac
