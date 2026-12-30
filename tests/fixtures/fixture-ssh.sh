#!/bin/sh
# An offline stand-in for ssh: each host under the fixture's devices/ is a
# device on this computer, with its own home, data and runtime directory, so a
# device window reaches a second daemon over the same bridge a real one uses.
# It runs the command as a noninteractive SSH login would, from an empty
# environment, with the window's matched cagents first on PATH, unless the
# device has another installed. Any other host does not resolve. See
# docs/fixtures.md#a-device.
set -eu

fixture=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd -P)
# shellcheck source=lib/fixture-home.sh
. "$fixture/bin/lib/fixture-home.sh"
require_fixture_home HOME

control=
forward=
compressed=
while [ "$#" -gt 0 ]; do
    case $1 in
        --) shift; break ;;
        -O) control=$2; shift 2 ;;
        -W) forward=$2; shift 2 ;;
        -o) [ "$2" != Compression=yes ] || compressed=1; shift 2 ;;
        -p | -l | -i | -F | -E) shift 2 ;;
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
# An `unreachable` file beside the device's home drops it off the network
# from the next connection on, as a sleeping or disconnected computer would.
if [ -e "$device/unreachable" ] || [ -e "$device/drop" ]; then
    echo "ssh: connect to host $host port 22: Connection refused" >&2
    exit 255
fi
# What a `refuses` file beside the home says is all SSH gets to say, as when it
# would have to ask for a password or about a host key.
if [ -f "$device/refuses" ]; then
    cat -- "$device/refuses" >&2
    exit 255
fi
# Multiplexing has nothing to share or stop: every stream runs on its own.
if [ -n "$control" ]; then
    exit 0
fi
# The device's loopback is this computer's, so a forward connects there, and
# says what SSH does where nothing listens.
if [ -n "$forward" ]; then
    exec /usr/bin/python3 -I -c '
import os, socket, sys, threading

host, port = sys.argv[1].rsplit(":", 1)
try:
    server = socket.create_connection((host.strip("[]"), int(port)))
except OSError as error:
    print(f"channel 0: open failed: connect failed: {error.strerror}", file=sys.stderr)
    print("stdio forwarding failed", file=sys.stderr)
    sys.exit(255)

def send():
    while data := os.read(0, 65536):
        server.sendall(data)
    server.shutdown(socket.SHUT_WR)

threading.Thread(target=send, daemon=True).start()
while data := server.recv(65536):
    sys.stdout.buffer.write(data)
    sys.stdout.buffer.flush()
os._exit(0)
' "$forward"
fi
[ "$#" -gt 0 ] || { echo "ssh: the fixture device takes a command" >&2; exit 255; }

require_fixture_path_in() {
    require_fixture_home "$1" "$2"
    case $fixture_home_resolved in
        "$3"/*) ;;
        *)
            printf 'fixture-ssh: refusing %s=%s: outside this fixture\n' "$1" "$fixture_home_resolved" >&2
            exit 1 ;;
    esac
}

# Check the entire login before creating directories or running the command.
require_fixture_path_in "device root" "$device" "$fixture/devices"
device=$fixture_home_resolved
require_fixture_path_in HOME "$device/home" "$device"
home=$fixture_home_resolved
require_fixture_path_in XDG_DATA_HOME "$device/data" "$device"
data=$fixture_home_resolved
require_fixture_path_in XDG_CONFIG_HOME "$device/config" "$device"
config=$fixture_home_resolved
require_fixture_path_in XDG_CACHE_HOME "$device/cache" "$device"
cache=$fixture_home_resolved
require_fixture_path_in XDG_STATE_HOME "$device/state" "$device"
state=$fixture_home_resolved
require_fixture_path_in CLAUDE_CONFIG_DIR "$home/.claude" "$home"
claude=$fixture_home_resolved
require_fixture_path_in CODEX_HOME "$home/.codex" "$home"
codex=$fixture_home_resolved
require_fixture_path_in XDG_RUNTIME_DIR "${XDG_RUNTIME_DIR:?}" "${fixture%/*}"
session_runtime=$fixture_home_resolved
require_fixture_path_in XDG_RUNTIME_DIR "$session_runtime/dev-$host" "$session_runtime"
runtime=$fixture_home_resolved

# The window or command that runs ssh has the matched cagents beside it. An
# `installed` link beside the device's home names the executables of another
# version instead, as on a device updated sooner or later than the window. The
# link itself is on PATH, so that pointing it elsewhere is an update that an
# open session notices.
if [ -L "$device/installed" ]; then
    products=$device/installed
    if [ ! -x "$products/cagents" ]; then
        echo "ssh: no cagents in $(readlink -- "$device/installed"), which the fixture device has installed" >&2
        exit 255
    fi
else
    caller=$(readlink "/proc/$PPID/exe" 2>/dev/null || true)
    products=${caller%/*}
    if [ -z "$caller" ] || [ ! -x "$products/cagents" ]; then
        echo "ssh: the fixture device runs the caller's matched cagents, and none is beside ${caller:-it}" >&2
        exit 255
    fi
fi
# Short, private and inside the task's runtime directory, which the
# evidence tool's cleanup owns, as does the marker below.
mkdir -p "$home" "$data" "$config" "$cache" "$state"
mkdir -p -m 700 "$runtime"
chmod 700 "$runtime"
# A real SSH login has the user's systemd manager, so the device's daemon
# starts in a user scope, and its lineage records can rule an unreadable
# process in a login's session scope out of a terminal, as on a real device.
# The private runtime directory hides it. A `user-manager` file beside the
# device's home lends it this computer's; the transient scopes it creates
# hold only this fixture's processes, which `stop` ends.
manager=/run/user/$(id -u)/systemd/private
if [ -e "$device/user-manager" ]; then
    if [ ! -S "$manager" ]; then
        echo "ssh: the fixture device's user-manager has no systemd user manager at $manager to lend" >&2
        exit 255
    fi
    mkdir -p -m 700 "$runtime/systemd"
    ln -sfn "$manager" "$runtime/systemd/private"
else
    rm -f "$runtime/systemd/private"
fi

# Relay only after validating the private login paths above.
exec env CAGENTS_FIXTURE_DEVICE_OF="$fixture" /usr/bin/python3 -I -c '
import runpy, sys

relay_command = runpy.run_path(sys.argv[1])["relay_command"]
sys.exit(relay_command(sys.argv[2], sys.argv[3], sys.argv[5:], bool(sys.argv[4])))
' "$fixture/bin/lib/fixture-link.py" "$device" "$host" "$compressed" env -i \
    HOME="$home" \
    USER="${USER:-fixture}" LOGNAME="${LOGNAME:-fixture}" \
    SHELL=/bin/sh \
    LANG="${LANG:-C.UTF-8}" \
    PATH="$products:$fixture/bin:/usr/local/bin:/usr/bin:/bin" \
    XDG_DATA_HOME="$data" \
    XDG_CONFIG_HOME="$config" \
    XDG_CACHE_HOME="$cache" \
    XDG_STATE_HOME="$state" \
    XDG_RUNTIME_DIR="$runtime" \
    CLAUDE_CONFIG_DIR="$claude" \
    CODEX_HOME="$codex" \
    CAGENTS_FIXTURE_DEVICE_OF="$fixture" \
    ${CAGENTS_DEVELOPMENT_DEVICE_STATS+CAGENTS_DEVELOPMENT_DEVICE_STATS="$CAGENTS_DEVELOPMENT_DEVICE_STATS"} \
    /bin/sh -c "$*"
