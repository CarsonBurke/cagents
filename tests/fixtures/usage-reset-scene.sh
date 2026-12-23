#!/bin/bash
# Prepare invented reset data in a running native-evidence fixture.
# seed once before save-seed; serve again after each start restores the seed.
set -euo pipefail
here=$(cd -- "$(dirname -- "$0")/../.." && pwd)
evidence() { "${CAGENTS_EVIDENCE_TOOL:-$here/scripts/native-evidence}" "$@"; }
command=${1:?usage: usage-reset-scene.sh seed|serve|mode PROVIDER MODE|plan NAME|login EMAIL|next-grant NAME}
case $command in
    seed)
        evidence env sh -c 'exec /usr/bin/python3 "$1" seed "$CAGENTS_EVIDENCE_FIXTURE"' sh "$here/tests/fixtures/usage-reset-fixture.py"
        ;;
    serve)
        # The private HOME/runtime let native-evidence stop attribute this
        # process. Redirect both outputs so an SSH caller never holds its pipe.
        evidence env sh -c '
            root=$CAGENTS_EVIDENCE_FIXTURE
            if [ -f "$root/usage-reset-server.pid" ] &&
                grep -qFxz "HOME=$root/home" "/proc/$(cat "$root/usage-reset-server.pid")/environ" 2>/dev/null &&
                grep -qFxz "$1" "/proc/$(cat "$root/usage-reset-server.pid")/cmdline" 2>/dev/null; then
                echo "fixture reset server is already running" >&2
                exit 2
            fi
            rm -f -- "$root/home/.claude/fixture-reset-api.json"
            /usr/bin/python3 "$1" serve "$root" >"$root/usage-reset-server.json" 2>"$root/usage-reset-server.log" &
            echo $! >"$root/usage-reset-server.pid"
            # Bounds only a hang (60 s); a started server ends the wait at once.
            for attempt in $(seq 1200); do
                [ -f "$root/home/.claude/fixture-reset-api.json" ] && exit 0
                kill -0 "$!" 2>/dev/null || break
                sleep 0.05
            done
            cat "$root/usage-reset-server.log" >&2
            exit 2
        ' sh "$here/tests/fixtures/usage-reset-fixture.py"
        ;;
    mode)
        provider=${2:?name claude or codex}
        mode=${3:?name success, error, disconnect, unconfirmed, depleted, limited, fable-unused, availability, weekly-fable, many-limits, unread or partly-unread}
        evidence env sh -c 'exec /usr/bin/python3 "$1" mode "$CAGENTS_EVIDENCE_FIXTURE" "$2" "$3"' sh \
            "$here/tests/fixtures/usage-reset-fixture.py" "$provider" "$mode"
        ;;
    plan)
        plan=${2:?name pro, max5x, max20x, ultra or unknown}
        evidence env sh -c 'exec /usr/bin/python3 "$1" plan "$CAGENTS_EVIDENCE_FIXTURE" "$2"' sh \
            "$here/tests/fixtures/usage-reset-fixture.py" "$plan"
        ;;
    login)
        email=${2:?email containing @}
        evidence env sh -c 'exec /usr/bin/python3 "$1" login "$CAGENTS_EVIDENCE_FIXTURE" "$2"' sh \
            "$here/tests/fixtures/usage-reset-fixture.py" "$email"
        ;;
    next-grant)
        grant=${2:?name fable or account}
        evidence env sh -c 'exec /usr/bin/python3 "$1" next-grant "$CAGENTS_EVIDENCE_FIXTURE" "$2"' sh \
            "$here/tests/fixtures/usage-reset-fixture.py" "$grant"
        ;;
    *) echo "unknown reset scene command: $command" >&2; exit 2 ;;
esac
