#!/bin/bash
# The chat as the person finds it after it was told of its agents and went on by
# itself: one had finished, one had failed and one asked, and it answered that one.
# agents-done.py plays the scene and checks the daemon's records first.
#
# A steps file for scripts/native-evidence, with the offline Claude:
#
#   scripts/native-evidence --task DIR pair --before REV --after REV \
#       --steps tests/fixtures/agents-done-scene.sh --together --width 1200
#
# Shoots agents-done. A side that doesn't tell chats of their agents has the chat at
# rest instead.
told=0
quiet=${AGENTS_DONE_QUIET:-10}

evidence cli project open '{fixture}/home/project' >/dev/null
channel=$(evidence cli --json channel spawn --repository '{fixture}/home/project' --title 'Release' |
    python3 -c 'import json,sys; print(json.load(sys.stdin)["data"]["channel"]["id"])')
evidence drive wait 'Open channel Release' --timeout 30 >/dev/null
evidence drive click 'Open channel Release' >/dev/null
evidence env sh -c 'exec python3 "$1" run --session --scene mixed --quiet "$2" --channel "$3" \
    --binaries "$CARGO_TARGET_DIR/dev-runtime"' scene "$tool/tests/fixtures/agents-done.py" "$quiet" "$channel" || told=$?
[ "$told" -eq 0 ] || [ "$SIDE" = before ] || echo "agents-done: the records are not as they should be" >&2
evidence drive hover 1,1 >/dev/null
sleep 2
evidence shot agents-done
[ "$SIDE" = before ] || exit "$told"
