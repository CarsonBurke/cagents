#!/bin/bash
# What a person can still do while the disk is full, or answers nobody, and
# what the window says meanwhile: storage-scene.sh [full|stalled|opening]
#
# With `opening` the window and its daemon end first, and cagents is opened on
# a disk that is already full, then once there is room again.
#
# Runs in a native-evidence session, whose daemon it replaces with one that
# storage-fault.c stands before. What commands said is in logs/storage-*.txt.
set -euo pipefail
here=$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")
. "$here/lib/fixture-home.sh"
export CAGENTS_EVIDENCE_TOOL=${CAGENTS_EVIDENCE_TOOL:-$here/../../scripts/native-evidence}
evidence() { "$CAGENTS_EVIDENCE_TOOL" --task "$CAGENTS_EVIDENCE_TASK" "$@"; }
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
fx=$CAGENTS_EVIDENCE_TASK/fixture
require_fixture_home CLAUDE_CONFIG_DIR "$fx/home/.claude"
frames=$fx/home/.claude/fixture-frames.jsonl
project=$fx/home/project
runtime=$CAGENTS_EVIDENCE_TASK/rt
marker=$fx/home/.cagents-fixture-storage
said=$CAGENTS_EVIDENCE_TASK/logs/storage-${1:-both}.txt
: >"$said"
trap 'rm -f -- "$marker"' EXIT

shot() { evidence shot "storage-$1" || printf 'no shot %s\n' "$1" >>"$said"; }
say() {
    local began=$EPOCHREALTIME status=0
    printf '$ cagents %s\n' "$*" >>"$said"
    timeout 12 "$CAGENTS_EVIDENCE_TOOL" --task "$CAGENTS_EVIDENCE_TASK" cli "$@" >>"$said" 2>&1 || status=$?
    awk -v a="$began" -v b="$EPOCHREALTIME" -v s="$status" 'BEGIN{printf "(exit %s after %.1f s)\n", s, b-a}' >>"$said"
}
press() {
    local at
    at=$(evidence drive --observer a11y observe 2>/dev/null | python3 -I -c 'import re,sys
for line in sys.stdin:
    m = re.search(r"\[a\d+\]\s+(\d+),\s+(\d+)\s+(\d+)x(\d+)\s+(.*)$", line)
    if m and re.match(sys.argv[1], m[5]):
        x, y, w, h = map(int, m.groups()[:4])
        print(f"{x + w // 2},{y + h // 2}")' "$1" | sed -n 1p)
    [ -n "$at" ] || { printf 'nothing to press for %s\n' "$1" >>"$said"; return 0; }
    evidence drive click "$at" --settle 1 >/dev/null
}
look() { printf -- '-- window: %s\n' "$1" >>"$said"; evidence drive --observer a11y observe >>"$said" 2>&1 || :; shot "$1"; }

# The session's daemon again, with the disk between it and the fixture.
cc -shared -fPIC -O1 -o "$CAGENTS_EVIDENCE_TASK/storage-fault.so" "$here/storage-fault.c"
python3 -I - "$runtime" "$CAGENTS_EVIDENCE_TASK/storage-fault.so" "$CAGENTS_EVIDENCE_TASK/logs/storage-daemon.log" <<'PY'
import os, signal, subprocess, sys, time
runtime, library, log = sys.argv[1:]
wanted = f"XDG_RUNTIME_DIR={runtime}".encode()

def daemon():
    for pid in filter(str.isdigit, os.listdir("/proc")):
        try:
            environ = open(f"/proc/{pid}/environ", "rb").read().split(b"\0")
            exe = os.readlink(f"/proc/{pid}/exe")
            if os.path.basename(exe) == "cagentsd" and wanted in environ:
                return int(pid), environ, exe, os.readlink(f"/proc/{pid}/cwd")
        except OSError:
            continue

pid, environ, exe, cwd = daemon() or sys.exit("no daemon runs in this session")
env = dict(e.split(b"=", 1) for e in environ if b"=" in e)
env[b"LD_PRELOAD"] = library.encode()
# The app starts a daemon of its own as soon as it misses this one.
for attempt in range(8):
    if found := daemon():
        # Asked, not killed: its supervisor would start a killed one again.
        os.kill(found[0], signal.SIGTERM)
        for _ in range(6000):
            if not os.path.exists(f"/proc/{found[0]}"):
                break
            time.sleep(.005)
        else:
            sys.exit("the session's daemon didn't stop")
    ours = subprocess.Popen([exe], env=env, cwd=cwd, start_new_session=True, stdin=subprocess.DEVNULL,
                            stdout=open(log, "a"), stderr=subprocess.STDOUT)
    time.sleep(2)
    if ours.poll() is None:
        print("daemon", ours.pid, "after", attempt)
        break
else:
    sys.exit("another daemon always came first")
PY
evidence cli project open "$project" >/dev/null
answer() {
    cat >"$frames" <<'FRAMES'
{"type":"assistant","uuid":"st-say-@TURN@","message":{"id":"st-say-@TURN@","role":"assistant","content":[{"type":"text","text":"The notes are tidy."}]}}
{"type":"result","uuid":"st-end-@TURN@","subtype":"success","is_error":false}
{"_end":true}
FRAMES
}
answer
channel=$(evidence cli --json channel spawn --repository "$project" --title 'Release checks' | python3 -c 'import json,re,sys
print(re.search(r"\"(?:channel_)?id\": ?\"([0-9a-f-]{36})\"", json.dumps(json.load(sys.stdin)))[1])')
for name in notes docs; do
    evidence cli agent spawn --provider claude --model haiku --surface chat --repository "$project" \
        --channel "$channel" --name $name --prompt "Tidy the $name" >/dev/null
    sleep 4
done
press 'Open channel Release checks'
sleep 2
look ready
if [ "${1:-}" = opening ]; then
    evidence drive type 'A draft from before' >/dev/null || :
    sleep 4
    python3 -I - "$runtime" "$CAGENTS_EVIDENCE_TASK/storage-window" <<'PY'
import os, pickle, sys
runtime, saved = sys.argv[1:]
wanted = f"XDG_RUNTIME_DIR={runtime}".encode()
for pid in filter(str.isdigit, os.listdir("/proc")):
    try:
        environ = open(f"/proc/{pid}/environ", "rb").read().split(b"\0")
        exe = os.readlink(f"/proc/{pid}/exe")
        if os.path.basename(exe) == "cagents-ui" and wanted in environ:
            arguments = open(f"/proc/{pid}/cmdline", "rb").read().split(b"\0")[:-1]
            pickle.dump((exe, arguments, environ, os.readlink(f"/proc/{pid}/cwd")), open(saved, "wb"))
            break
    except OSError:
        continue
else:
    sys.exit("no window runs in this session")
PY
    evidence nested niri msg action close-window >/dev/null
    sleep 2
    evidence cli daemon stop-for-rebuild --including-subagents >>"$said" 2>&1 || :
    sleep 2
    echo full >"$marker"
    # Not through `relaunch`, which ends the session when no window comes.
    python3 -I - "$CAGENTS_EVIDENCE_TASK/storage-window" "$CAGENTS_EVIDENCE_TASK/storage-fault.so" "$CAGENTS_EVIDENCE_TASK/logs/storage-window.log" <<'PY'
import pickle, subprocess, sys
saved, library, log = sys.argv[1:]
exe, arguments, environ, cwd = pickle.load(open(saved, "rb"))
env = dict(e.split(b"=", 1) for e in environ if b"=" in e)
env[b"LD_PRELOAD"] = library.encode()
subprocess.Popen(arguments, executable=exe, env=env, cwd=cwd, start_new_session=True,
                 stdin=subprocess.DEVNULL, stdout=open(log, "a"), stderr=subprocess.STDOUT)
PY
    sleep 20
    look opening-full
    say agent list
    press 'Try again'
    sleep 15
    look opening-retried
    rm -f -- "$marker"
    sleep 3
    press 'Try again'
    sleep 15
    look opening-back
    press 'Open channel Release checks'
    look opening-channel
    say agent list
    exit
fi
for word in ${1:-full stalled}; do
    printf '\n======== %s\n' "$word" >>"$said"
    echo "$word" >"$marker"
    say agent list
    say agent send notes "Say it again ($word, command)"
    say agent spawn --provider claude --model haiku --surface chat --repository "$project" --channel "$channel" --name "new-$word" --prompt 'Look around'
    say channel rename --channel "$channel" "Renamed $word"
    say channel list
    look "$word-commands"
    press 'Chat pane docs'
    press 'Message'
    evidence drive type "Typed while $word" >/dev/null || :
    evidence drive key Return >/dev/null || :
    sleep 4
    look "$word-sent"
    press 'New channel in project|New channel'
    sleep 3
    look "$word-channel"
    press 'Notices'
    look "$word-notices"
    evidence drive key Escape >/dev/null || :
    sleep 25
    look "$word-later"
    rm -f -- "$marker"
    sleep 15
    printf -- '---- the disk is back\n' >>"$said"
    look "$word-back"
    say agent list
    say channel list
    for name in notes docs; do say agent status $name; done
done
