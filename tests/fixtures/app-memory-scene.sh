#!/bin/bash
# How much memory cagents and other desktop apps for coding agents use for the
# same work: one project open, then ten terminals that have each printed 5,000
# lines. See "Memory beside other apps" in docs/performance.md.
#
#   tests/fixtures/app-memory-scene.sh BENCH_DIR APP ROUND
#
# APP is cagents, vscode, t3 or orca. BENCH_DIR, outside any checkout, holds
#   apps/APP/          the published build, unpacked: VS Code's tar.gz, the
#                      .deb of T3 Code or Orca, or cagents' Linux tar.gz
#   project-src        a bare Git repository, the project each app opens
#   pw/package         playwright-core, which drives the Electron apps
# Each run starts the app with an empty home on a private headless desktop, in
# a native session slot, and appends two lines to BENCH_DIR/results.jsonl.
# Nothing is signed in, and Claude Code and Codex are not on the app's PATH.
# Run it on the build host, from a user shell. Two apps may run side by side;
# don't run anything else from BENCH_DIR/apps meanwhile, since every process
# started from there is counted. While an Electron app runs, any program on this
# computer can drive it through its debugging port.
set -euo pipefail

here=$(cd -- "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")" && pwd)
scene=$here/app-memory-scene
[ $# -ge 3 ] || { sed -n '2,21p' "$0" >&2; exit 2; }
bench=$(realpath "$1") app=$2 round=$3
run=$bench/run/$app
case $app in
    vscode) port=9333 program=$(echo "$bench"/apps/vscode/*/code) ;;
    t3) port=9334 program=$(echo "$bench"/apps/t3/opt/*/t3code) ;;
    orca) port=9335 program=$(echo "$bench"/apps/orca/opt/*/orca-ide) ;;
    cagents) port='' program=$(find "$bench/apps/cagents" -name cagents-ui -type f -print -quit) ;;
    *) printf 'app-memory-scene: unknown app %s\n' "$app" >&2; exit 2 ;;
esac
[ -x "$program" ] || { printf 'app-memory-scene: no %s in %s/apps\n' "$app" "$bench" >&2; exit 2; }
app_environment=("HOME=$run/home" "XDG_CONFIG_HOME=$run/config" "XDG_DATA_HOME=$run/data"
    "XDG_CACHE_HOME=$run/cache" "XDG_STATE_HOME=$run/state" "APP_MEMORY_SCENE=$app")

# The desktop: KWin without an output, holding a nested niri that the harness drives.
if [ "${4:-}" = session ]; then
    mktemp -d "/run/user/$(id -u)/ams.XXXXXX" >"$run/runtime"
    exec env -i "PATH=$HOME/.local/bin:/usr/bin:/bin" LANG=C.UTF-8 "USER=$USER" SHELL=/bin/bash \
        "HOME=$run/desktop" "XDG_RUNTIME_DIR=$(<"$run/runtime")" \
        "XDG_CONFIG_HOME=$run/desktop/config" "XDG_DATA_HOME=$run/desktop/data" \
        "XDG_CACHE_HOME=$run/desktop/cache" "XDG_STATE_HOME=$run/desktop/state" \
        dbus-run-session -- kwin_wayland --virtual --no-lockscreen --socket "ams-$app" \
        --width 1600 --height 1000 --exit-with-session "$(readlink -f "$0") $bench $app $round desktop" \
        >"$run/kwin.log" 2>&1
elif [ "${4:-}" = desktop ]; then
    arguments=()
    [ -z "$port" ] || arguments=(--ozone-platform=wayland --password-store=basic
        --remote-debugging-address=127.0.0.1 "--remote-debugging-port=$port")
    [ "$app" != vscode ] || arguments+=("$run/project")
    cd "$run/project" # cagents opens on the folder it starts in
    settings=("PATH=$run/bin" "${app_environment[@]}")
    niri-harness start --name "ams-$app" --root "$run/harness" --backend window --width 1600 --timeout 60 \
        "${settings[@]/#/--env=}" -- "$program" "${arguments[@]}" >"$run/harness.log" 2>&1 || true
    env >"$run/desktop.env"
    touch "$run/ready"
    exec sleep infinity
fi

# Some of these apps move their own processes to other scopes, so stopping the
# session's scope doesn't end them all.
stop() {
    local ours
    ours="^$(printf %s "$bench" | sed 's/[][\\.*^$+?(){}|]/\\&/g')/(apps|run)/$app/"
    systemctl --user stop "ams-$app.scope" 2>/dev/null || true
    pkill -f "$ours" || true
    sleep 1
    pkill -KILL -f "$ours" || true
    # The desktop's portals mount a filesystem in its runtime directory.
    local runtime mount
    runtime=$(cat "$run/runtime" 2>/dev/null) || return 0
    for mount in "$runtime"/{doc,gvfs}; do fusermount -uzq "$mount" 2>/dev/null || true; done
    rm -rf --one-file-system -- "$runtime" || printf 'app-memory-scene: left %s behind\n' "$runtime" >&2
}
harness() {
    local desktop
    mapfile -t desktop < <(grep -E '^(HOME|XDG_[A-Z_]*|DBUS_SESSION_BUS_ADDRESS|WAYLAND_DISPLAY|LANG)=' "$run/desktop.env")
    env -i "PATH=$HOME/.local/bin:/usr/bin:/bin" "${desktop[@]}" \
        "$HOME/.local/bin/niri-harness" --session "ams-$app" "$@"
}
measure() {
    sleep 20 # until what the last step started has finished
    /usr/bin/python3 -I "$scene/measure.py" "$bench" "$app" --seconds 30 --label "$1" --round "$round" |
        tee -a "$run/results.jsonl"
}
drive() { (cd "$bench" && timeout 120 node "$scene/drive.mjs" "$bench" "$app" "$port" "$scene/work.sh" "$1"); }

stop
if [ -n "$port" ] && (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then
    printf 'app-memory-scene: port %s, which drives %s, is in use\n' "$port" "$app" >&2
    exit 1
fi
rm -rf --one-file-system -- "$run"
mkdir -p "$run"/{home,config/Code/User,data,cache,state,desktop,bin}
# The system's programs, without the agents an app would start by itself.
cp -Ps /usr/bin/* "$run/bin/" 2>/dev/null || true
rm -f "$run"/bin/{claude,codex,copilot,code}
git -c advice.detachedHead=false clone -q --depth 1 "file://$bench/project-src" "$run/project"
printf '{"security.workspace.trust.enabled": false}\n' >"$run/config/Code/User/settings.json"
trap stop EXIT
/usr/bin/python3 -I "$here/../../scripts/native_slots.py" run --wait 1800 "$HOME/.cache/cagents-native-ui.lock" -- \
    systemd-run --user --scope --quiet --collect --unit="ams-$app" -p MemoryMax=12G -p RuntimeMaxSec=900 \
    "$0" "$bench" "$app" "$round" session >"$run/session.log" 2>&1 </dev/null &
session=$!
until [ -e "$run/ready" ]; do
    kill -0 "$session" 2>/dev/null || { cat "$run"/*.log >&2; exit 1; }
    sleep 0.5
done

sleep 5
if [ "$app" = cagents ]; then
    harness exec -- env "${app_environment[@]}" "$(dirname "$program")/cagents" project open "$run/project" >/dev/null
    measure open
    for _ in {1..10}; do
        harness key ctrl+shift+t >/dev/null
        sleep 1.8
        harness type "bash $scene/work.sh" >/dev/null
        harness key Return >/dev/null
        sleep 1
    done
    harness shot terminals >/dev/null
else
    drive open
    measure open
    drive terminals
fi

running=0
for pid in $(pgrep -fx 'sleep 100000'); do
    ! tr '\0' '\n' <"/proc/$pid/environ" 2>/dev/null | grep -qx "APP_MEMORY_SCENE=$app" || running=$((running + 1))
done
[ "$running" = 10 ] || { printf 'app-memory-scene: %s ran the work in %s terminals, not 10\n' "$app" "$running" >&2; exit 1; }
measure terminals
cat "$run/results.jsonl" >>"$bench/results.jsonl"
