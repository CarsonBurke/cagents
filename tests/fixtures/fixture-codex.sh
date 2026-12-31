#!/bin/sh
# The native-evidence fixture's `codex`: one of the offline Codex app-server
# peers in tests/fixtures, which `scripts/native-evidence start SIDE --codex
# PEER` copies into $FIXTURE/libexec/codex and names in its `peer` file. A
# session started without --codex has no `codex` on PATH, so the app sees Codex
# as not installed, as before.
#
#   tool-rows        codex-tool-rows.py: each prompt plays one turn of tool,
#                    collaboration and event items, started then completed.
#   child-errors     codex-child-errors.py: subagent diagnostics and failed turns.
#   terminal-escape  terminal-escape-codex.py: streamed terminal escapes.
#   usage-resets     codex-usage-resets.py: invented reset inventory/consumes.
#   permission-review codex-permission-review.py: a prompt that waits on a
#                    command approval, and the Permission reviewer's verdicts.
#
# On a terminal, any of them runs codex-terminal.js instead, Codex's
# interactive CLI as a terminal pane shows it.
#
# Each peer wants a private root (mode 0700, the fixture), CODEX_HOME beneath
# it and a private XDG_RUNTIME_DIR; this supplies the root and CODEX_HOME.
set -eu
. "$(dirname -- "$(readlink -f -- "$0")")/lib/fixture-home.sh"

# Installed as $FIXTURE/bin/codex: its own location is the root, since neither
# the app nor the daemon promises to pass the fixture's variables on.
fixture=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd -P)
require_fixture_home CODEX_HOME "${CODEX_HOME:-$fixture/home/.codex}"
CODEX_HOME=$fixture_home_resolved
export CODEX_HOME
case "$CODEX_HOME/" in "$fixture/"*) ;; *)
    echo 'codex: fixture home must be beneath its private root' >&2; exit 2 ;;
esac
peers=$fixture/libexec/codex
# Hold the real login terminal open for native busy-label recovery checks.
# Status remains immediate; neither path contacts a provider.
command=${1:-}
# A terminal's launch puts cagents' hooks before the command.
case $command in --config=*) command=${2:-}; [ "$command" != login ] || shift ;; esac
if [ "$command" = login ]; then
    fixture_codex_home=$CODEX_HOME
    # An account being added has a home of its own, so the file in the
    # fixture's own home holds those sign-ins too.
    for hold in "$fixture_codex_home" "$fixture/home/.codex"; do
        [ ! -f "$hold/fixture-sign-in-seconds" ] || break
    done
    if [ "${2:-}" != status ] && [ -f "$hold/fixture-sign-in-seconds" ]; then
        delay=$(head -n 1 "$hold/fixture-sign-in-seconds")
        case $delay in ''|*[!0-9]*) echo 'codex: fixture-sign-in-seconds must hold whole seconds' >&2; exit 2 ;; esac
        sleep "$delay"
    fi
    printf '%s\n' 'Successfully logged in'
    exit 0
fi
# A terminal pane runs Codex's interactive CLI rather than an app server: hand
# it to the offline terminal Codex, under node as an npm installation runs, so
# cagents recognizes and observes it as Codex.
terminal_codex=$fixture/libexec/codex-terminal/codex
if [ -t 0 ] && [ -t 1 ] && [ -f "$terminal_codex" ]; then
    case ${1:-} in
        app-server | exec | mcp | mcp-server | --version) ;;
        *) exec node "$terminal_codex" "$@" ;;
    esac
fi
peer=$(cat -- "$peers/peer" 2>/dev/null) || peer=
case $peer in
    tool-rows) script=codex-tool-rows.py root=CAGENTS_TOOL_ROWS_FIXTURE_ROOT ;;
    child-errors) script=codex-child-errors.py root=CAGENTS_CHILD_ERROR_FIXTURE_ROOT ;;
    terminal-escape) script=terminal-escape-codex.py root=CAGENTS_ESCAPE_FIXTURE_ROOT ;;
    usage-resets) script=codex-usage-resets.py root=CAGENTS_USAGE_RESETS_FIXTURE_ROOT ;;
    permission-review) script=codex-permission-review.py root=CAGENTS_PERMISSION_REVIEW_FIXTURE_ROOT ;;
    *)
        echo "codex: the fixture has no Codex peer; start the session with --codex tool-rows, child-errors, terminal-escape, usage-resets or permission-review" >&2
        exit 127
        ;;
esac
# The guarded account home is explicit or supplied by this installed fixture.
mkdir -p -- "$CODEX_HOME"
# $root is one of the names above.
eval "$root=\$fixture; export $root"
exec python3 -I "$peers/$script" "$@"
