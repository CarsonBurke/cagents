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

# A power cut can leave an empty file, which a shell runs without complaint.
unset CAGENTS_REPLACED_CURRENT
code=127
if [ -s "$prefix/current/bin/$program" ]; then
    "$prefix/current/bin/$program" "$@"
    code=$?
else
    echo "$0: $prefix/current/bin/$program is missing or empty" >&2
fi
# It could not be run, says so itself (70), or was ended by a fault of its own.
# Any other answer is an answer, and one that somebody ended stays ended.
# `cannot_run` in start.rs decides the same, and can tell the numbers of Linux
# and macOS apart: 135 and 138 are a bus error on one of them each.
case $code in
    70 | 126 | 127 | 13[2-6] | 138 | 139) ;;
    *) exit "$code" ;;
esac
[ -s "$prefix/previous/bin/$program" ] || exit "$code"
broken=$(readlink "$prefix/current" 2>/dev/null || :)
case $broken in
    versions/*)
        broken=${broken#versions/}
        case $broken in */* | '') ;; *) export CAGENTS_REPLACED_CURRENT=$broken ;; esac
        ;;
esac
exec "$prefix/previous/bin/$program" "$@"
