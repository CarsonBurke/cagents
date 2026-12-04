#!/bin/bash
# Saves the commands in saved-commands-scene/ into a running native-evidence
# session's daemon, as the user, for the palette's `/` mode and the Commands
# view. Run it once with a session started, then stop and save-seed:
#   CAGENTS_EVIDENCE_TASK=$task tests/fixtures/saved-commands-scene.sh seed
# The definitions are invented; their runs start the offline synthetic Claude.
set -euo pipefail
here=$(cd -- "$(dirname -- "$0")/../.." && pwd)
evidence() { "${CAGENTS_EVIDENCE_TOOL:-$here/scripts/native-evidence}" "$@"; }
command=${1:?usage: saved-commands-scene.sh seed}
case $command in
    seed)
        # The definition travels as an argument, so this also works with
        # CAGENTS_EVIDENCE_REMOTE, where the fixture is on the build host.
        for definition in "$here"/tests/fixtures/saved-commands-scene/*.json; do
            evidence env sh -c '
                file=$CAGENTS_EVIDENCE_FIXTURE/saved-command-$1
                printf "%s\n" "$2" >"$file"
                "$CARGO_TARGET_DIR/dev-runtime/cagents" command create --definition "$file"
            ' sh "${definition##*/}" "$(cat -- "$definition")"
        done
        ;;
    *) echo "unknown saved-commands scene command: $command" >&2; exit 2 ;;
esac
