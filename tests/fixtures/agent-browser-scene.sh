#!/bin/bash
# Agent browser panes, offline: a terminal agent session in a channel runs
# `cagents browser open` with its own agent authority, against invented pages
# served inside the fixture (tests/fixtures/agent-browser-pages.py). The page
# server records each request with the cookies it carried, which shows whose
# browser profile a page ran in.
#
# The app must run the CEF engine, which keeps each agent's pages apart:
#
#   export CAGENTS_EVIDENCE_TASK=~/.local/state/cev/agent-pages
#   export CAGENTS_EVIDENCE_REMOTE=fw16          # from a cagents session
#   scripts/native-evidence build after . --cef
#   scripts/native-evidence start after --width 1600 --height 900
#   tests/fixtures/agent-browser-scene.sh live
#   tests/fixtures/agent-browser-scene.sh agent cy /check 8
#   tests/fixtures/agent-browser-scene.sh requests
#   tests/fixtures/agent-browser-scene.sh stop
#   scripts/native-evidence stop
#
# `live` starts the page server, opens the fixture's project, starts a channel
# named "Agent pages" and, in it, the terminal agent bea, whose first turn
# opens /set: a page that signs bea's profile in with a cookie. It waits for
# the page to load. `agent NAME PATH [COUNT]` starts another agent in the
# channel that opens PATH COUNT times (default 1); 8 is all an agent may have
# open, so a popup from its pages is refused. `requests` prints what the
# server saw, `url PATH` the address of a page, for opening one as the person.
# `serve` only starts the server and prints its address, for pages the
# person opens. `stop` stops the server, which stops itself after 30 minutes
# anyway.
#
# Every command runs through scripts/native-evidence, so the scene works from
# a User shell beside the session or, with CAGENTS_EVIDENCE_REMOTE, over SSH.
set -euo pipefail
: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"

here=$(cd -- "$(dirname -- "$0")/../.." && pwd)
evidence() { "${CAGENTS_EVIDENCE_TOOL:-$here/scripts/native-evidence}" "$@"; }
# Runs a shell script in the fixture's environment, with the scene's
# directory in $pages. It writes nowhere outside the marked fixture.
in_fixture() {
    local script=$1
    shift
    evidence env bash -c '
        set -euo pipefail
        [ -f "$CAGENTS_EVIDENCE_FIXTURE/.cagents-fixture-root" ] || {
            echo "agent-browser-scene: $CAGENTS_EVIDENCE_FIXTURE is not a fixture" >&2
            exit 1
        }
        pages=$CAGENTS_EVIDENCE_FIXTURE/agent-pages
        '"$script" bash "$@"
}

page() {
    local port
    port=$(in_fixture 'cat "$pages/port"' | tail -n 1)
    printf 'http://127.0.0.1:%s%s\n' "$port" "$1"
}

# How many requests the server has seen for page $1.
requests_for() {
    in_fixture 'awk -v page="$1" "\$1 == page" "$pages/requests.log" | wc -l' "$1" | tail -n 1
}

stop_server() {
    in_fixture '[ ! -s "$pages/server.pid" ] || kill "$(cat "$pages/server.pid")" 2>/dev/null || true
        rm -f "$pages/server.pid"'
}

# Starts agent $1 in the scene's channel, opening page $2 $3 times in its
# first turn, and waits for the server to see that many more requests for it.
start_agent() {
    local name=$1 path=$2 count=${3:-1} cagents channel url command before seen=0
    cagents=$(in_fixture 'printf "%s\n" "$CARGO_TARGET_DIR/dev-runtime/cagents"' | tail -n 1)
    channel=$(in_fixture 'cat "$pages/channel"' | tail -n 1)
    url=$(page "$path")
    before=$(requests_for "$path")
    command="for page in \$(seq $count); do '$cagents' browser open '$url' || exit; done"
    # The synthetic Claude runs this as a Bash tool call in its next turn,
    # with the authority the daemon gave its session.
    in_fixture 'printf "%s\n" "$1" >"$CLAUDE_CONFIG_DIR/fixture-run-once"' "$command"
    evidence cli --json agent spawn --provider claude --surface terminal \
        --permission-mode bypassPermissions --repository "$(in_fixture 'printf "%s\n" "$CAGENTS_EVIDENCE_FIXTURE/project"' | tail -n 1)" \
        --channel "$channel" --name "$name" "Open $path" >/dev/null
    for _ in $(seq 60); do
        seen=$(($(requests_for "$path") - ${before:-0}))
        [ "$seen" -ge "$count" ] && return 0
        sleep 1
    done
    echo "agent-browser-scene: $name opened $seen of $count pages at $path" >&2
    return 1
}

serve() {
    local server
    server=$(<"$here/tests/fixtures/agent-browser-pages.py")
    stop_server
    in_fixture '
        mkdir -p "$pages"
        rm -f "$pages/port" "$pages/requests.log"
        printf "%s" "$1" >"$pages/server.py"
        touch "$pages/requests.log"
        setsid nohup timeout 1800 python3 -I "$pages/server.py" "$pages" \
            >/dev/null 2>&1 </dev/null &
        echo $! >"$pages/server.pid"
        for _ in $(seq 50); do [ -s "$pages/port" ] && exit 0; sleep 0.1; done
        echo "agent-browser-scene: the page server did not start" >&2
        exit 1
    ' "$server"
}

case "${1:-}" in
serve)
    serve
    page /
    ;;
live)
    serve
    project=$(in_fixture 'printf "%s\n" "$CAGENTS_EVIDENCE_FIXTURE/project"' | tail -n 1)
    evidence cli project open "$project" >/dev/null
    channel=$(evidence cli --json channel spawn --repository "$project" --title 'Agent pages' |
        jq -er '.data.channel.id')
    in_fixture 'printf "%s\n" "$1" >"$pages/channel"' "$channel"
    start_agent bea /set
    echo "$channel"
    ;;
agent)
    [ "$#" -ge 3 ] || { echo "usage: $0 agent NAME PATH [COUNT]" >&2; exit 2; }
    start_agent "$2" "$3" "${4:-1}"
    ;;
url)
    page "${2:?usage: $0 url PATH}"
    ;;
requests)
    in_fixture 'cat "$pages/requests.log"'
    ;;
stop)
    stop_server
    ;;
*)
    echo "usage: $0 serve | live | agent NAME PATH [COUNT] | url PATH | requests | stop" >&2
    exit 2
    ;;
esac
