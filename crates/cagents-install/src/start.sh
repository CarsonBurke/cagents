#!/bin/sh
# Starts cagents, whoever asks for it: PREFIX/start cagents daemon start
#
# It lives beside the versions, not in one, so that a version which cannot run
# here does not keep the one before it from starting. It changes nothing. For
# commands that end by themselves.
set -u
prefix=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P) || exit 1
[ $# -gt 0 ] || { echo "usage: $0 PROGRAM [ARGUMENT...]" >&2; exit 2; }
program=$1
shift

"$prefix/current/bin/$program" "$@"
code=$?
# It could not be run, says so itself (70), or was ended by a fault of its own.
# Any other answer is an answer, and one that somebody ended stays ended. The
# same list is `cannot_run` in start.rs.
case $code in
    70 | 126 | 127 | 13[2-6] | 138 | 139) ;;
    *) exit "$code" ;;
esac
[ -x "$prefix/previous/bin/$program" ] || exit "$code"
exec "$prefix/previous/bin/$program" "$@"
