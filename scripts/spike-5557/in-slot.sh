#!/bin/bash
# Spike #5557: take a free native slot (non-blocking) and run "$@" inside a
# private virtual KWin session, as scripts/native-evidence does.
set -u
lock=/var/tmp/cagents-fw16-native.lock
root=/var/tmp/spike5557-kwin
for path in "$lock" "$lock.1" "$lock.2"; do
    exec 9>>"$path"
    if flock -n 9; then
        echo "holding native slot $path"
        rm -rf "$root"; mkdir -p "$root"/{home,config,data,cache,state,run}; chmod 700 "$root/run"
        { echo '#!/bin/bash'; printf '%q ' "$@"; echo; } >"$root/cmd.sh"; chmod +x "$root/cmd.sh"
        timeout -k 5 900 env -u DISPLAY -u WAYLAND_DISPLAY -u WAYLAND_SOCKET -u NIRI_SOCKET \
            HOME="$root/home" XDG_RUNTIME_DIR="$root/run" XDG_CONFIG_HOME="$root/config" \
            XDG_DATA_HOME="$root/data" XDG_CACHE_HOME="$root/cache" XDG_STATE_HOME="$root/state" \
            setpriv --pdeathsig TERM dbus-run-session -- setpriv --pdeathsig TERM \
            kwin_wayland --virtual --no-lockscreen --socket spike5557 --width 1280 --height 800 \
            --exit-with-session "$root/cmd.sh" 2>"$root/kwin.log"
        status=$?
        rm -rf "$root"
        exit "$status"
    fi
    exec 9>&-
done
echo "no native slot free"
exit 69
