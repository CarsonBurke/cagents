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
    if [ -n "${SPIKE_NIRI_SCALE:-}" ]; then
        # The nested niri's winit window opens at a fixed size; make KWin fill
        # its output with it so niri's output is the full WIDTHxHEIGHT.
        printf '[General]\ncount=1\nrules=1\n\n[1]\nDescription=fill\nfullscreen=true\nfullscreenrule=2\n' >"$session/config/kwinrulesrc"
    fi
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

if [ -n "${SPIKE_NIRI_SCALE:-}" ]; then
    # Nest niri (winit backend, on the GPU through KWin) at a fractional output
    # scale, with a rootless Xwayland for CEF's X11 ozone and the scripted
    # input-method-v2 client, then run the scenarios against niri instead.
    cfg=$out/niri.kdl
    cat >"$cfg" <<KDL
output "winit" { scale $SPIKE_NIRI_SCALE; }
animations { off; }
hotkey-overlay { skip-at-startup; }
prefer-no-csd
screenshot-path null
KDL
    before=$(ls "$XDG_RUNTIME_DIR")
    niri -c "$cfg" >"$out/niri.log" 2>&1 &
    niri_pid=$!
    niri_socket='' wayland=''
    for _ in $(seq 100); do
        sleep 0.1
        for f in $(ls "$XDG_RUNTIME_DIR"); do
            case $f in niri.*.sock) grep -qxF "$f" <<<"$before" || niri_socket=$XDG_RUNTIME_DIR/$f ;; esac
            case $f in wayland-[0-9]) grep -qxF "$f" <<<"$before" || wayland=$f ;; esac
        done
        [ -n "$niri_socket" ] && [ -n "$wayland" ] && break
    done
    export NIRI_SOCKET=$niri_socket WAYLAND_DISPLAY=$wayland
    sleep 1
    NIRI_SOCKET=$niri_socket niri msg --json outputs >"$out/niri-outputs.json"
    read -r width height < <(/usr/bin/python3 -I -c '
import json, sys
o = next(iter(json.load(open(sys.argv[1])).values()))
m = o["modes"][o["current_mode"]]
print(m["width"], m["height"])' "$out/niri-outputs.json")
    echo "[session] niri at scale $SPIKE_NIRI_SCALE: $wayland, physical ${width}x${height}"
    display=:${SPIKE_X_DISPLAY:-57}
    Xwayland "$display" -rootless -noreset >"$out/xwayland.log" 2>&1 &
    xwayland_pid=$!
    export DISPLAY=$display
    "${SPIKE_IM_EXE:-$here/target/release/cef-frame-path}" --spike-input-method-v2 &
    im_pid=$!
    sleep 1
    trap 'kill $im_pid $xwayland_pid 2>/dev/null; niri msg action quit --skip-confirmation 2>/dev/null; sleep 0.5; kill $niri_pid 2>/dev/null' EXIT
fi
while read -r label rest; do
    case $label in ''|'#'*) continue ;; esac
    echo "[session] scenario $label: $rest"
    limit=$(grep -o 'SPIKE_TIMEOUT=[0-9]*' <<<"$rest" | cut -d= -f2 || true)
    # shellcheck disable=SC2086
    env SPIKE_LABEL="$label" SPIKE_OUT="$out" SPIKE_W="$width" SPIKE_H="$height" $rest \
        timeout -k 5 "${limit:-90}" "$exe" >"$out/$label.out" 2>"$out/$label.err" || echo "[session] $label exited $?"
    grep '^SPIKE_RESULT' "$out/$label.out" >>"$out/results.jsonl" || echo "[session] $label: no result"
    sleep 1
done <"$scenarios"
