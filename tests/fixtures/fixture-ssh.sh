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
# An `unreachable` file beside the device's home drops it off the network
# from the next connection on, as a sleeping or disconnected computer would.
if [ -e "$device/unreachable" ] || [ -e "$device/drop" ]; then
    echo "ssh: connect to host $host port 22: Connection refused" >&2
    exit 255
fi
# Multiplexing has nothing to share or stop: every stream runs on its own.
if [ -n "$control" ]; then
    exit 0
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

# The window or command that runs ssh has the matched cagents beside it.
caller=$(readlink "/proc/$PPID/exe" 2>/dev/null || true)
products=${caller%/*}
if [ -z "$caller" ] || [ ! -x "$products/cagents" ]; then
    echo "ssh: the fixture device runs the caller's matched cagents, and none is beside ${caller:-it}" >&2
    exit 255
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

# A slow link: `link-bytes-per-second` beside the device's home paces what
# this computer sends it, and `download-bytes-per-second` what it sends this
# computer, so a transfer's progress can be seen either way.
pace() {
    value=0
    if [ -f "$device/$1" ]; then
        value=$(cat "$device/$1")
        case $value in
            '' | *[!0-9]* | 0*) echo "ssh: $1 must be a positive whole number" >&2; exit 255 ;;
        esac
    fi
    printf %s "$value"
}
rate=$(pace link-bytes-per-second)
down_rate=$(pace download-bytes-per-second)

# The link between the two, as this ssh carries it. Beside the device's home,
# `freeze` stops it carrying anything either way while the file exists, as a
# link that silently drops packets would; `drop` ends it at once, as a cut
# link does once SSH notices. Both apply to connections already open, so a
# session the window keeps open can be lost; `drop` also refuses new ones.
# The relay ends when this computer closes the stream, as ssh's would.
exec env CAGENTS_FIXTURE_DEVICE_OF="$fixture" /usr/bin/python3 -I -c '
import os, select, signal, subprocess, sys, time

device, host, rate, down_rate = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4])
publish_fault = os.path.join(device, "drop-after-published-file")
publish_path = expected_text = None
try:
    with open(publish_fault, "rb") as marker:
        path, expected_text = marker.read(16385).split(b"\n", 1)
    publish_path = os.path.realpath(os.path.join(device, os.fsdecode(path)))
    if not expected_text or len(expected_text) > 8192 or not publish_path.startswith(device + "/"):
        raise ValueError("expected a device-relative file path and 1 to 8192 bytes of text")
except FileNotFoundError:
    pass
except ValueError as error:
    sys.exit(f"fixture-ssh: invalid drop-after-published-file: {error}")

write_seen, recent_request = False, b""
child = subprocess.Popen(sys.argv[5:], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
to_device, from_device = child.stdin.fileno(), child.stdout.fileno()
for fd in (0, 1, to_device, from_device):
    os.set_blocking(fd, False)
# What each side has sent and the other has yet to take.
outbound, inbound = bytearray(), bytearray()
reading, answering = True, True
LIMIT = 256 * 1024
started, paced, down_paced = time.monotonic(), 0, 0

def knob(name):
    return os.path.exists(os.path.join(device, name))

def lost():
    child.send_signal(signal.SIGHUP)
    sys.stderr.write(f"Connection to {host} closed by remote host.\n")
    sys.stderr.flush()
    os._exit(255)

def drop_published_reply():
    if not write_seen or not knob("drop-after-published-file"):
        return
    try:
        with open(publish_path, "rb") as published:
            if published.read(len(expected_text) + 1) != expected_text:
                return
        # Claim the one-shot fault before dropping the stream so a
        # reconnect can read the file and save the latest draft.
        os.unlink(publish_fault)
    except FileNotFoundError:
        return
    lost()

while True:
    if knob("drop"):
        lost()
    frozen = knob("freeze")
    # A link idle for a while banks at most a second of its rate, as a real
    # one does, so a transfer that starts late is paced from its start.
    elapsed = time.monotonic() - started
    allowance = len(outbound)
    if rate:
        paced = max(paced, int((elapsed - 1) * rate))
        allowance = min(allowance, int(elapsed * rate) - paced)
    answer_allowance = len(inbound)
    if down_rate:
        down_paced = max(down_paced, int((elapsed - 1) * down_rate))
        answer_allowance = min(answer_allowance, int(elapsed * down_rate) - down_paced)
    wanted = []
    if not frozen:
        if reading and len(outbound) < LIMIT:
            wanted.append((0, select.POLLIN))
        if allowance > 0:
            wanted.append((to_device, select.POLLOUT))
        if answering and len(inbound) < LIMIT:
            wanted.append((from_device, select.POLLIN))
        if answer_allowance > 0:
            wanted.append((1, select.POLLOUT))
    poller = select.poll()
    for fd, events in wanted:
        poller.register(fd, events)
    waiting = (rate and allowance <= 0 and outbound) or (
        down_rate and answer_allowance <= 0 and inbound
    )
    for fd, events in poller.poll(20 if waiting and not frozen else 200):
        try:
            if fd == 0:
                chunk = os.read(0, 65536)
                outbound += chunk
                reading = bool(chunk)
                if expected_text is not None and not write_seen:
                    inspected = recent_request + chunk
                    write_seen = expected_text in inspected
                    recent_request = inspected[-len(expected_text):]
            elif fd == to_device:
                sent = os.write(to_device, outbound[:max(allowance, 0)])
                del outbound[:sent]
                paced += sent
            elif fd == from_device:
                chunk = os.read(from_device, 65536)
                if chunk:
                    drop_published_reply()
                inbound += chunk
                answering = bool(chunk)
            elif fd == 1:
                sent = os.write(1, inbound[:max(answer_allowance, 0)])
                del inbound[:sent]
                down_paced += sent
        except BlockingIOError:
            pass
        except (BrokenPipeError, ConnectionResetError):
            if fd in (1, 0):
                # This computer went away: so does the session.
                child.send_signal(signal.SIGHUP)
                child.wait()
                os._exit(255)
            reading, outbound = False, bytearray()
    if not reading and not outbound and not child.stdin.closed:
        child.stdin.close()
    if not answering and not inbound:
        break
code = child.wait()
os._exit(code if code >= 0 else 255)
' "$device" "$host" "$rate" "$down_rate" env -i \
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
