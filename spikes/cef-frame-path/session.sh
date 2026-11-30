#!/bin/bash
# Runs a list of scenarios inside a private headless KWin (virtual backend)
# on the build host, holding one of the shared native session slots the way
# scripts/native-evidence does. Usage (on fw16):
#   session.sh WIDTH HEIGHT SCENARIO_FILE OUT_DIR
# Each SCENARIO_FILE line is "label ENV=VALUE ..." passed to the prototype.
set -euo pipefail
width=$1 height=$2 scenarios=$(realpath "$3") out=$(realpath -m "$4")
here=$(cd "$(dirname "$0")" && pwd)
repo=${CAGENTS_REPO:-$HOME/Documents/repositories/cagents}
exe=${SPIKE_EXE:-$here/target/release/cef-frame-path}
lock=${CAGENTS_EVIDENCE_NATIVE_LOCK:-/var/tmp/cagents-fw16-native.lock}
mkdir -p "$out"

if [ "${1:-}" != __inner ] && [ -z "${SPIKE_INNER:-}" ]; then
    # Take a native slot (kept on fd 9 for the life of the session).
    exec {queue}>>"$lock.queue"
    slot_args=() slot_fds=()
    while IFS= read -r path; do
        exec {fd}>>"$path"
        slot_fds+=("$fd")
        slot_args+=(--slot-fd "$fd")
    done < <(/usr/bin/python3 -I "$repo/scripts/native_slots.py" paths "$lock")
    index=$(/usr/bin/python3 -I "$repo/scripts/native_slots.py" acquire --queue-fd "$queue" "${slot_args[@]}" \
        --wait 1200 --parent-pid $$)
    exec 9>&"${slot_fds[$index]}"
    for fd in "$queue" "${slot_fds[@]}"; do exec {fd}>&-; done
    echo "[session] holding native slot $index"

    session=$out/session
    rm -rf "$session"
    mkdir -p -m 700 "$session/runtime"
    mkdir -p "$session"/{home,config,data,cache,state}
    # KWin activates an input method only when the virtual keyboard is on.
    printf '[Wayland]\nVirtualKeyboardEnabled=true\n' >"$session/config/kwinrc"
    started=$SECONDS
    status=0
    # Hard limit well under the 30-minute slot rule.
    timeout -k 10 1200 setpriv --pdeathsig TERM "$repo/scripts/memory-capped" --name 'cef frame-path spike' \
        env -u DISPLAY -u WAYLAND_DISPLAY -u WAYLAND_SOCKET \
        HOME="$session/home" XDG_RUNTIME_DIR="$session/runtime" XDG_CONFIG_HOME="$session/config" \
        XDG_DATA_HOME="$session/data" XDG_CACHE_HOME="$session/cache" XDG_STATE_HOME="$session/state" \
        SPIKE_INNER=1 SPIKE_EXE="$exe" \
        dbus-run-session -- kwin_wayland ${SPIKE_XWAYLAND:+--xwayland} --virtual --no-lockscreen --socket spike-cef \
        --width "$width" --height "$height" ${SPIKE_KWIN_SCALE:+--scale "$SPIKE_KWIN_SCALE"} \
        ${SPIKE_IM:+--inputmethod "$here/im.sh"} --exit-with-session \
        "$0 $width $height $scenarios $out" >"$out/kwin.log" 2>&1 9>&- || status=$?
    echo "[session] released slot after $((SECONDS - started)) s (status $status)"
    exit "$status"
fi

# Inside the compositor.
cd "$(dirname "$exe")"
export LD_LIBRARY_PATH="$(dirname "$exe")${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
while read -r label rest; do
    case $label in ''|'#'*) continue ;; esac
    echo "[session] scenario $label: $rest"
    # shellcheck disable=SC2086
    env SPIKE_LABEL="$label" SPIKE_OUT="$out" SPIKE_W="$width" SPIKE_H="$height" $rest \
        timeout -k 5 90 "$exe" >"$out/$label.out" 2>"$out/$label.err" || echo "[session] $label exited $?"
    grep '^SPIKE_RESULT' "$out/$label.out" >>"$out/results.jsonl" || echo "[session] $label: no result"
    sleep 1
done <"$scenarios"
