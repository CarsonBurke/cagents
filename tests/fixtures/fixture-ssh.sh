#!/bin/sh
# An offline stand-in for ssh: each host under the fixture's devices/ is a
# device on this computer, with its own home, data and runtime directory, so a
# device window reaches a second daemon over the same bridge a real one uses.
# It runs the command as a noninteractive SSH login would, from an empty
# environment, with the window's matched cagents first on PATH. Any other
# host does not resolve. See docs/fixtures.md#a-device.
set -eu

fixture=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd -P)
# shellcheck source=lib/fixture-home.sh
. "$fixture/bin/lib/fixture-home.sh"
require_fixture_home HOME

control=
while [ "$#" -gt 0 ]; do
    case $1 in
        --) shift; break ;;
        -O) control=$2; shift 2 ;;
        -o | -p | -l | -i | -F | -E) shift 2 ;;
        -*) shift ;;
        *) break ;;
    esac
done
[ "$#" -gt 0 ] || { echo "usage: ssh [options] [--] host [command]" >&2; exit 255; }
host=$1
shift
case $host in
    *[!A-Za-z0-9_-]* | '') host_ok= ;;
    *) host_ok=1 ;;
esac
device=$fixture/devices/$host
if [ -z "$host_ok" ] || [ ! -d "$device" ]; then
    echo "ssh: Could not resolve hostname $host: Name or service not known" >&2
    exit 255
fi
# Multiplexing has nothing to share or stop: every stream runs on its own.
if [ -n "$control" ]; then
    exit 0
fi
[ "$#" -gt 0 ] || { echo "ssh: the fixture device takes a command" >&2; exit 255; }
require_fixture_home HOME "$device/home"

# The window or command that runs ssh has the matched cagents beside it.
caller=$(readlink "/proc/$PPID/exe" 2>/dev/null || true)
products=${caller%/*}
if [ -z "$caller" ] || [ ! -x "$products/cagents" ]; then
    echo "ssh: the fixture device runs the caller's matched cagents, and none is beside ${caller:-it}" >&2
    exit 255
fi
# Short, private and inside the task's runtime directory, which the
# evidence tool's cleanup owns, as does the marker below.
runtime=${XDG_RUNTIME_DIR:?}/dev-$host
mkdir -p "$device/home" "$device/data" "$device/config" "$device/cache" "$device/state"
mkdir -p -m 700 "$runtime"
chmod 700 "$runtime"

# A slow link: `link-bytes-per-second` beside the device's home paces what
# this computer sends it, so a transfer's progress can be seen.
rate=
if [ -f "$device/link-bytes-per-second" ]; then
    rate=$(cat "$device/link-bytes-per-second")
    case $rate in
        '' | *[!0-9]* | 0*) echo "ssh: link-bytes-per-second must be a positive whole number" >&2; exit 255 ;;
    esac
fi

login() {
    exec env -i \
        HOME="$device/home" \
        USER="${USER:-fixture}" LOGNAME="${LOGNAME:-fixture}" \
        SHELL=/bin/sh \
        LANG="${LANG:-C.UTF-8}" \
        PATH="$products:$fixture/bin:/usr/local/bin:/usr/bin:/bin" \
        XDG_DATA_HOME="$device/data" \
        XDG_CONFIG_HOME="$device/config" \
        XDG_CACHE_HOME="$device/cache" \
        XDG_STATE_HOME="$device/state" \
        XDG_RUNTIME_DIR="$runtime" \
        CLAUDE_CONFIG_DIR="$device/home/.claude" \
        CODEX_HOME="$device/home/.codex" \
        CAGENTS_FIXTURE_DEVICE_OF="$fixture" \
        "$@"
}

if [ -z "$rate" ]; then
    login /bin/sh -c "$*"
fi
# The pacer ends when this computer closes the stream, as ssh's would.
CAGENTS_FIXTURE_DEVICE_OF=$fixture /usr/bin/python3 -I -c '
import os, sys, time
rate = int(sys.argv[1])
step = max(1, min(rate // 10, 65536))
try:
    while chunk := os.read(0, step):
        os.write(1, chunk)
        time.sleep(len(chunk) / rate)
except BrokenPipeError:
    pass
' "$rate" | login /bin/sh -c "$*"
