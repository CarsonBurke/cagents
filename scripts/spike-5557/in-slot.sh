#!/bin/bash
# Spike #5557: take a free native slot (non-blocking), run "$@" inside a
# private niri-harness window session, then stop the session and release.
set -u
lock=/var/tmp/cagents-fw16-native.lock
session=spike5557
for path in "$lock" "$lock.1" "$lock.2"; do
    exec 9>>"$path"
    if flock -n 9; then
        echo "holding native slot $path"
        niri-harness start --name "$session" --backend window --width 1280 --no-window-wait \
            --idle-timeout 0 --timeout 120 -- sleep 1500 >/dev/null || { echo "start failed"; exit 1; }
        timeout 900 niri-harness --session "$session" exec --keep-awake -- "$@"
        status=$?
        niri-harness stop --session "$session" >/dev/null 2>&1 || niri-harness --session "$session" stop >/dev/null 2>&1
        exit "$status"
    fi
    exec 9>&-
done
echo "no native slot free"
exit 69
