#!/bin/bash
# A project with six hundred open issues, for native evidence of Issues in the
# composer's + menu: the list, its search, the issues somebody already has, and
# a pasted list. Every name and issue is invented.
#
# Run in a session, from a steps file or a shell on the build host, with
# CAGENTS_EVIDENCE_TASK naming a scripts/native-evidence task (see "Native
# evidence" in docs/development.md):
#
#   scripts/native-evidence start after --width 1500
#   tests/fixtures/attach-issues-scene.sh open    # seeds, and opens the project
#   tests/fixtures/attach-issues-scene.sh copy    # a list of 33 to paste
#
# `open` makes octo-org/atlas, seeds its 604 open issues, six of which an open
# pull request takes, and opens the project. `copy` puts 33 numbers on the
# session's clipboard, one a line, two of them issues that aren't open.
set -euo pipefail

here=$(cd -- "$(dirname -- "$0")/../.." && pwd)
evidence() { "${CAGENTS_EVIDENCE_TOOL:-$here/scripts/native-evidence}" "$@"; }

cmd_open() {
    evidence cli project open \
        "$(evidence env python3 -I "$here/tests/fixtures/attach-issues.py")" >/dev/null
}

cmd_copy() {
    # wl-copy stays behind to serve the clipboard; it must not keep the output
    # of this command open.
    evidence nested sh -c '
        { seq 1204 1234; echo 97; echo 98; } | wl-copy --type text/plain >/dev/null 2>&1'
}

: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"
case ${1:-} in
    open) cmd_open ;;
    copy) cmd_copy ;;
    *) sed -n '2,18p' "$0" >&2; exit 2 ;;
esac
