#!/bin/bash
# Native evidence of what chats are called: in their tabs, over the
# conversation, in the sidebar and in Resume. Every agent is offline.
#
# Start a side with --acp, which offers Muse beside the synthetic Claude. A
# remote `pair` steps file runs:
#   CAGENTS_EVIDENCE_TASK=$task "$tool/tests/fixtures/chat-names-scene.sh"
# Run the pair once more with --width 900 for the narrow layout.
#
# It shoots
#   two-chats   a channel holding a chat asked something longer than a title,
#               and an empty new chat beside it
#   muse-chat   a chat with Muse, which gives every conversation two random
#               words for a name
#   resume      Resume listing those, and a Muse conversation held outside
#               cagents
set -euo pipefail
here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
. "$here/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
evidence() { "${CAGENTS_EVIDENCE_TOOL:-$here/../../scripts/native-evidence}" "$@"; }
. "$here/lib/palette.sh"
fixture=$CAGENTS_EVIDENCE_TASK/fixture
[ -x "$fixture/bin/muse-upstream" ] || {
    echo 'chat-names-scene: start the side with --acp' >&2
    exit 2
}

shot() {
    evidence drive hover 1,1 >/dev/null
    sleep 1
    evidence shot "$1"
}
# Clicks the last text matching $1.
press() {
    local at
    at=$(evidence drive observe 2>/dev/null |
        sed -nE "/$1/s/^ *\[t[0-9]+\] +([0-9]+), +([0-9]+) +([0-9]+)x([0-9]+).*/\1 \2 \3 \4/p" |
        tail -1 | awk '{printf "%d,%d", $1 + $3 / 2, $2 + $4 / 2}')
    [ -n "$at" ] || {
        echo "chat-names-scene: nothing on screen reads $1" >&2
        return 1
    }
    evidence drive click "$at" >/dev/null
}
# A step that fails leaves a picture of what was on screen.
trap 'evidence shot failed-step >/dev/null 2>&1 || true' ERR

# A conversation held with Muse outside cagents: listed under the name Muse
# picked, with a log that says Muse picked it.
evidence env python3 - "$fixture/home/project" <<'PYTHON'
import json, os, sys, time
from pathlib import Path

ID = "0199a2b4-5c6d-7e8f-9a0b-1c2d3e4f5a6b"
NAME = "weathered-planetesimal"
ASKED = "Compare the two import paths and keep the faster one"
state = Path(os.environ["CAGENTS_EVIDENCE_FIXTURE"]) / "acp/muse"
(state / "sessions").mkdir(parents=True, exist_ok=True)
index = state / "index.json"
listed = json.loads(index.read_text()) if index.exists() else {}
listed[ID] = {"cwd": sys.argv[1], "title": NAME,
              "updatedAt": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())}
index.write_text(json.dumps(listed))
(state / "sessions" / f"{ID}.jsonl").write_text(json.dumps(
    {"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": ASKED}}) + "\n")
folder = Path(os.environ["XDG_DATA_HOME"]) / "muse/sessions" / time.strftime("%Y/%m/%d") / ID
folder.mkdir(parents=True, exist_ok=True)
with open(folder / "session.jsonl", "w") as log:
    for kind, payload in (
        ("session.name.changed", {"source": "automatic", "new_name": NAME}),
        ("runtime.session", {"kind": "run", "run_id": ID,
                             "event": {"kind": "started", "prompt": ASKED}}),
    ):
        log.write(json.dumps({
            "schema_version": 1, "stream": {"kind": "session", "id": ID}, "record_type": "event",
            "durability": "durable", "recorded_at": time.time_ns() // 1000, "payload_type": kind,
            "payload_schema_version": 1, "payload": payload}) + "\n")
PYTHON
evidence env sh -c 'printf "%s\n" "The font cache is read twice." >"$HOME/.claude/fixture-reply.md"'

evidence cli project open "$fixture/home/project" >/dev/null
evidence drive wait project --timeout 30 >/dev/null

evidence drive key ctrl+shift+g >/dev/null
evidence drive wait 'appears here' --timeout 30 >/dev/null
# The hint, whose last letter is misread at times.
press 'Messag'
evidence drive type 'Work out why the first paint of a long conversation takes so long and then make it quicker' >/dev/null
evidence drive key Return >/dev/null
evidence drive wait 'read twice' --timeout 45 >/dev/null
evidence drive key ctrl+t >/dev/null
sleep 3
shot two-chats

evidence drive key ctrl+shift+g >/dev/null
sleep 3
evidence drive key ctrl+m >/dev/null
evidence drive wait models --timeout 20 >/dev/null
evidence drive type muse >/dev/null
evidence drive key Return >/dev/null
evidence drive wait models --gone --timeout 20 >/dev/null
press 'Messag'
evidence drive type 'Please tidy the release notes' >/dev/null
evidence drive key Return >/dev/null
evidence drive wait 'Fake answer' --timeout 45 >/dev/null
sleep 2
shot muse-chat

palette 'Resume conversation'
evidence drive wait 'Resume' --timeout 30 >/dev/null
# The conversations Muse lists arrive after the ones cagents saved.
sleep 8
shot resume
