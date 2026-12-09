#!/bin/sh
# The native-evidence fixture's `xdg-open`, ahead of the system's on the
# app's PATH and registered as the fixture desktop's web handler for the
# OpenURI portal. It records what would have opened, a link or a local
# path, in $FIXTURE/state/opened-urls, one per line.
set -eu
. "$(dirname -- "$(readlink -f -- "$0")")/lib/fixture-home.sh"
require_fixture_home HOME
fixture=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
require_fixture_home HOME "$fixture/home"
require_fixture_home XDG_STATE_HOME "$fixture/state/opened-urls"
[ "$#" -eq 1 ] || {
    printf '%s\n' 'Usage: xdg-open { file | URL }' >&2
    exit 1
}
mkdir -p -- "$fixture/state"
printf '%s\n' "$1" >>"$fixture/state/opened-urls"
