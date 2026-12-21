#!/bin/bash
# Offline Claude reasoning rows in the actual native app. Run inside a ready
# native-evidence session; no live provider/account/model is contacted.
#
#   scripts/native-evidence start before --width 1200 --height 900 --ui-trace --codex tool-rows
#   CAGENTS_EVIDENCE_TASK=... tests/fixtures/reasoning-row-scene.sh wide
#   CAGENTS_EVIDENCE_TASK=... tests/fixtures/reasoning-row-scene.sh narrow
#   CAGENTS_EVIDENCE_TASK=... tests/fixtures/reasoning-row-scene.sh web
#   scripts/native-evidence stop
#
# Repeat both scenes with the other side at the same 1200x900 viewport. Narrow
# adds a blank thread beside the existing conversation and cycles both panes
# to one third, which shares the workspace into two roughly 270px panes. The
# inspector stays docked; no window resize or second provider is needed. For
# the remote pair route, run wide then narrow in the same steps file with
# CAGENTS_EVIDENCE_TASK=$task and "$tool/tests/fixtures/reasoning-row-scene.sh".
#
# The first turn interleaves reasoning with successful commands, read/search/
# edit/tool steps, a failed command, and an acknowledged background command.
# It retains finished-empty and active-empty reasoning and a live latest line.
# All thought and command frames use shapes consumed by Claude's wire adapter.
# A 40-second empty-live pause covers the no-text state. The final 600-second
# pause leaves the turn busy for interaction and capture;
# stop the evidence session afterward. Commands only describe synthetic output.
set -euo pipefail
. "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
require_fixture_home CLAUDE_CONFIG_DIR "$CAGENTS_EVIDENCE_TASK/fixture/home/.claude"
require_fixture_home CODEX_HOME "$CAGENTS_EVIDENCE_TASK/fixture/home/.codex"

scene=${1:?usage: reasoning-row-scene.sh wide|narrow|web|coordination|diagnostics|refresh-core|refresh-notices|activity|agents|plan|contentless|hidden-subagent|lone-thinking|settled-notices|tool-cards|narration|launch-report}
case "$scene" in wide|narrow|web|coordination|diagnostics|refresh-core|refresh-notices|activity|agents|plan|contentless|hidden-subagent|lone-thinking|settled-notices|tool-cards|narration|launch-report) ;; *) exit 2 ;; esac
transcript_right=810
if [ "$scene" = narrow ]; then transcript_right=535; fi
here=$(cd -- "$(dirname -- "$0")" && pwd)
evidence() { "${CAGENTS_EVIDENCE_TOOL:-$here/../../scripts/native-evidence}" "$@"; }
: "${CAGENTS_EVIDENCE_TASK:?name a ready native-evidence task}"
fixture=$CAGENTS_EVIDENCE_TASK/fixture
config=$fixture/home/.claude
# Never create a provider directory except inside an existing evidence fixture.
[ -d "$fixture/bin" ] && [ -d "$fixture/home/project/.git" ] && [ -d "$config" ] || {
    printf '%s\n' 'reasoning-row-scene: start native-evidence first' >&2
    exit 2
}
wide_ready=$fixture/state/reasoning-row-scene-wide
narrow_done=$fixture/state/reasoning-row-scene-narrow
web_done=$fixture/state/reasoning-row-scene-web
coordination_done=$fixture/state/reasoning-row-scene-coordination
initial_spawn=$fixture/state/reasoning-row-scene-spawn.json

shot() {
    evidence drive hover 1,1 >/dev/null
    sleep 1
    evidence shot "$1"
}

first_reasoning_row() {
    # The baseline caption says Thinking; the new row contains its first line.
    evidence drive --json observe | /usr/bin/python3 -c '
import json,sys
runs=json.load(sys.stdin)["runs"]
matches=[r for r in runs if "thinking" in r["text"].lower() or "ssuming" in r["text"].lower()]
if not matches: raise SystemExit("reasoning-row-scene: no visible reasoning row")
r=min(matches,key=lambda r:(r["y"],r["x"]))
print("{},{}".format(round(r["x"]+r["width"]/2),round(r["y"]+r["height"]/2)))
'
}

expanded_shot() {
    local row
    row=$(first_reasoning_row)
    evidence drive click "$row" >/dev/null
    evidence drive wait afterward --timeout 15 >/dev/null
    shot "$1"
    # Expanding in a narrow pane can move the header as its scroll anchor
    # settles. Locate it again rather than clicking the old body position.
    row=$(first_reasoning_row)
    evidence drive click "$row" >/dev/null
    evidence drive wait afterward --gone --timeout 15 >/dev/null
}

# OCR references are derived again after every disclosure or scroll, since
# native layout can move the header. Overlapping OCR runs on one line count once.
locate_row() {
    evidence drive --json observe |
        /usr/bin/python3 "$here/reasoning-row-scene/locate.py" "$1" "${2:-0}" "$transcript_right"
}

scroll_top() {
    evidence drive scroll --at 280,400 v -- -30 >/dev/null
    sleep 1
}

find_row() {
    local point
    if point=$(locate_row "$1" "${2:-0}"); then printf '%s\n' "$point"; return; fi
    scroll_top
    for _ in 1 2 3 4 5 6; do
        if point=$(locate_row "$1" "${2:-0}"); then printf '%s\n' "$point"; return; fi
        evidence drive scroll --at 280,400 v -- 5 >/dev/null
        sleep 1
    done
    printf 'reasoning-row-scene: row not visible: %s\n' "$1" >&2
    evidence drive --json observe | /usr/bin/python3 -c 'import json,sys
for run in json.load(sys.stdin)["runs"]: print(run["x"], run["y"], repr(run["text"]), file=sys.stderr)' || true
    evidence shot "debug-row-not-visible" >&2 || true
    return 1
}

click_row() {
    local point
    point=$(find_row "$1" "${2:-0}")
    evidence drive click "$point" >/dev/null
    sleep 1
}

# A coordination row's detail opens and closes from its context menu, as it
# does from the row itself.
row_detail() {
    local point
    point=$(find_row "$1")
    evidence drive click --button right "$point" >/dev/null
    sleep 1
    evidence drive click "$2" >/dev/null
    sleep 1
}

text_visible() {
    locate_row "$1" >/dev/null
}

# Focus the two native tabs, rather than sending Alt+1/Alt+2 to the draft.
narrow_layout() {
    # Ctrl+T creates an unsent draft. The hosted chat stores the default half
    # width; a new draft in this compact workspace stores a full-width choice.
    evidence drive key ctrl+t >/dev/null
    sleep 2
    # This scene fixes the window at 1200x900. Focus its native tabs directly
    # so nested-compositor shortcuts cannot type into the empty draft.
    # While its neighbour stays full, cycling the first pane advances its
    # stored preference: half -> two thirds -> full -> one third. The second
    # pane then needs one cycle from full to one third; the pair fits and the
    # strip expands their spare space equally.
    evidence drive click 390,22 >/dev/null
    sleep 1
    for _ in 1 2 3; do
        evidence drive key alt+w >/dev/null
        sleep 1
    done
    evidence drive click 650,22 >/dev/null
    sleep 1
    evidence drive key alt+w >/dev/null
    sleep 1
    evidence drive click 390,22 >/dev/null
    sleep 1
    sleep 1
}

# A single expanded mixed group covers Read/Search, Changes and a generic MCP
# tool. The latter's literal input/output verifies its own nested disclosure.
align_row() {
    local point y steps
    point=$(find_row "$1" "${2:-0}")
    y=${point#*,}
    if [ "$y" -gt 200 ]; then
        steps=$(( (y - 140) / 50 ))
        evidence drive scroll --at 280,400 v -- "$steps" >/dev/null
        sleep 1
    fi
}

tools_details() {
    local prefix=$1
    scroll_top
    if ! text_visible '\bRead src'; then click_row '\bEdited\b'; fi
    align_row '^Used\b'
    if ! text_visible '\bInspection\b'; then click_row '^Used\b'; fi
    find_row '\bInspection\b' >/dev/null
    shot "${prefix}rows-tools-expanded"
    # Restore both disclosure levels; opening the next scene must not depend
    # on whether a long output happened to remain outside the viewport.
    click_row '^Used\b'
    scroll_top
    click_row '\bEdited\b'
    scroll_top
}

# Keep the failed command's original diagnostic alongside a running group and
# its nested success/running commands. No command is executed by this fixture.
outcome_details() {
    local prefix=$1 mixed_parent=false failure_pattern='exit ?1' failure_index=0
    scroll_top
    # The baseline filters the empty thought and merges this failure into
    # the mixed group. Newer UI preserves the thought and its group boundary.
    if ! text_visible '(an printf|ried to run)'; then
        click_row '\bEdited\b'
        mixed_parent=true
    else
        click_row '(an printf|ried to run)'
        # New headers keep one full preview; a long command can fade the
        # appended exit status, so use the common outer/nested prefix.
        failure_pattern='(an printf|ried to run)'
        failure_index=1
    fi
    align_row "$failure_pattern" "$failure_index"
    if ! text_visible '\bRefused\b'; then click_row "$failure_pattern" "$failure_index"; fi
    find_row '\bRefused\b' >/dev/null
    # OCR may split the leading verb from the stable count.
    if ! text_visible 'fixture.log.ready'; then click_row '2 commands'; fi
    local point y steps
    point=$(find_row "$failure_pattern" "$failure_index")
    y=${point#*,}
    if [ "$y" -gt 200 ]; then
        steps=$(( (y - 160) / 60 ))
        evidence drive scroll --at 280,400 v -- "$steps" >/dev/null
        sleep 1
    fi
    shot "${prefix}rows-outcomes-expanded"
    click_row '2 commands'
    click_row "$failure_pattern" "$failure_index"
    scroll_top
    if [ "$mixed_parent" = true ]; then click_row '\bEdited\b'; else click_row '(an printf|ried to run)'; fi
    scroll_top
}

# Standalone ancillary scenes use explicitly named workspaces. This avoids
# depending on a long-running core actor closing before the next view opens.
spawn_scene() {
    local provider=$1 model=$2 prompt=$3 receipt=$4 title=$5 channel_json channel
    channel_json=$(evidence cli --json channel spawn --repository "$fixture/home/project" --title "$title")
    channel=$(printf '%s' "$channel_json" | /usr/bin/python3 -c 'import json,sys; print(json.load(sys.stdin)["data"]["channel"]["id"])')
    evidence cli --json agent spawn --provider "$provider" --model "$model" --surface chat \
        --repository "$fixture/home/project" --channel "$channel" --prompt "$prompt" >"$receipt"
    # A session that has only just started can miss the first shortcut.
    local opened=false
    for _ in 1 2 3; do
        evidence drive key ctrl+shift+p >/dev/null
        # The palette's field no longer names commands, and its placeholder
        # is no accessible name; its commands are listed beneath it.
        if evidence drive wait 'Open settings' --timeout 5 >/dev/null 2>&1 ||
            evidence drive wait 'Search commands' --timeout 1 >/dev/null 2>&1; then
            opened=true
            break
        fi
        # Close a palette that opened too late to be seen before trying again.
        evidence drive key Escape >/dev/null
        sleep 1
    done
    [ "$opened" = true ] || { printf '%s\n' 'reasoning-row-scene: command palette did not open' >&2; exit 1; }
    evidence drive type "# $title" >/dev/null
    evidence drive key Return >/dev/null
}

scroll_bottom() {
    evidence drive scroll --at 280,400 v -- 40 >/dev/null
    sleep 1
}

copy_contains() {
    # This reads only the clipboard belonging to native-evidence's nested
    # compositor. Never use a clipboard command in the invoking host shell.
    evidence nested wl-paste --no-newline | /usr/bin/python3 -c '
import sys
value=sys.stdin.read()
if sys.argv[1] not in value: raise SystemExit("private clipboard did not retain "+sys.argv[1])
print("Verified private clipboard contains "+sys.argv[1])
' "$1"
}

# A bounded refresh against main after background-notice normalization changed.
# Keep the original reasoning frames, but omit redundant old disclosure shots.
if [ "$scene" = refresh-core ]; then
    cp "$here/reasoning-row-scene/frames.jsonl" "$config/fixture-frames.jsonl.next"
    mv "$config/fixture-frames.jsonl.next" "$config/fixture-frames.jsonl"
    evidence cli project open "$fixture/home/project" >/dev/null
    spawn_scene claude haiku 'Fixture: retry the permission probe and verify cleanup.' \
        "$initial_spawn" 'Reasoning refresh'
    ready=false
    for _ in 1 2 3 4 5 6 7 8 9 10; do
        if rg -q '"uuid":"rows-running-1-ack"' "$config/projects"; then ready=true; break; fi
        sleep 2
    done
    [ "$ready" = true ] || { printf '%s\n' 'reasoning-row-scene: command stream did not finish' >&2; exit 1; }
    # Both revisions reach the second live-text delta before the first shot.
    sleep 46
    scroll_top
    shot refresh-working
    outcome_details refresh-
    narrow_layout
    transcript_right=535
    scroll_top
    shot refresh-narrow-working
    printf '%s\n' 'Captured working reasoning, failed/running commands and narrow working reasoning.'
    exit 0
fi

# One turn's activity while it works and after it finishes. An empty thought
# opens the turn; a background command keeps the command group running while
# a second empty thought is live, and then while a newer command runs in a
# group of its own. The receipt arrives and the turn ends.
if [ "$scene" = activity ]; then
    cp "$here/reasoning-row-scene/activity.jsonl" "$config/fixture-frames.jsonl.next"
    mv "$config/fixture-frames.jsonl.next" "$config/fixture-frames.jsonl"
    evidence cli project open "$fixture/home/project" >/dev/null
    spawn_scene claude haiku 'Fixture: wait for the receipt and confirm the worktree.' \
        "$fixture/state/reasoning-activity-spawn.json" 'Turn activity'
    ready=false
    for _ in 1 2 3 4 5 6 7 8 9 10; do
        if rg -q '"uuid":"activity-wait-1-ack"' "$config/projects"; then ready=true; break; fi
        sleep 2
    done
    [ "$ready" = true ] || { printf '%s\n' 'reasoning-row-scene: background command did not start' >&2; exit 1; }
    sleep 4
    scroll_top
    shot activity-working
    ready=false
    for _ in $(seq 30); do
        if rg -q '"uuid":"activity-check-1-call"' "$config/projects"; then ready=true; break; fi
        sleep 1
    done
    [ "$ready" = true ] || { printf '%s\n' 'reasoning-row-scene: the second command did not start' >&2; exit 1; }
    sleep 3
    scroll_top
    shot activity-working-next
    finished=false
    for _ in $(seq 60); do
        if rg -q '"uuid":"activity-answer-1"' "$config/projects"; then finished=true; break; fi
        sleep 1
    done
    [ "$finished" = true ] || { printf '%s\n' 'reasoning-row-scene: the turn did not finish' >&2; exit 1; }
    sleep 3
    scroll_top
    shot activity-finished
    printf '%s\n' 'Captured a working turn at two points and the same turn finished.'
    exit 0
fi

# A long agentic turn as Claude sends it: most thoughts are only a signature
# (or redacted), between commands, with one summarized thought. Captured
# while a signature-only thought is live, twice while the 8-second thought
# after a finished command runs, then finished, then with each command group
# open.
if [ "$scene" = contentless ]; then
    cp "$here/reasoning-row-scene/contentless.jsonl" "$config/fixture-frames.jsonl.next"
    mv "$config/fixture-frames.jsonl.next" "$config/fixture-frames.jsonl"
    evidence cli project open "$fixture/home/project" >/dev/null
    spawn_scene claude haiku 'Fixture: run the probe and confirm the cleanup.' \
        "$fixture/state/reasoning-contentless-spawn.json" 'Contentless thoughts'
    ready=false
    for _ in $(seq 40); do
        if rg -q '"uuid":"contentless-cd-1-result"' "$config/projects"; then ready=true; break; fi
        sleep 1
    done
    [ "$ready" = true ] || { printf '%s\n' 'reasoning-row-scene: the commands did not start' >&2; exit 1; }
    sleep 2
    scroll_top
    shot contentless-working
    thinking=false
    for _ in $(seq 40); do
        if rg -q '"uuid":"contentless-verify-1-result"' "$config/projects"; then thinking=true; break; fi
        sleep 1
    done
    [ "$thinking" = true ] || { printf '%s\n' 'reasoning-row-scene: the probe was not verified' >&2; exit 1; }
    sleep 2
    scroll_top
    shot contentless-thinking-early
    sleep 4
    shot contentless-thinking-later
    finished=false
    for _ in $(seq 90); do
        if rg -q '"uuid":"contentless-answer-1"' "$config/projects"; then finished=true; break; fi
        sleep 1
    done
    [ "$finished" = true ] || { printf '%s\n' 'reasoning-row-scene: the turn did not finish' >&2; exit 1; }
    sleep 3
    scroll_top
    shot contentless-finished
    click_row '\bcommands?\b'
    scroll_top
    shot contentless-finished-expanded
    click_row '\bcommands?\b'
    click_row '\bcommands?\b' 1
    scroll_top
    shot contentless-finished-expanded-second
    printf '%s\n' 'Captured a turn of signature-only thoughts working, finished and expanded.'
    exit 0
fi

# One command, then a long thought with nothing to read, then the answer:
# the command's row, the group counting on as its strip while the agent
# thinks, and once it answers the row again with how long the agent thought
# under it, at one scroll position, then the row opened.
if [ "$scene" = lone-thinking ]; then
    rm -f "$config/fixture-release.lone-think" "$config/fixture-release.lone-answer"
    cp "$here/reasoning-row-scene/lone-thinking.jsonl" "$config/fixture-frames.jsonl.next"
    mv "$config/fixture-frames.jsonl.next" "$config/fixture-frames.jsonl"
    evidence cli project open "$fixture/home/project" >/dev/null
    spawn_scene claude haiku 'Fixture: verify the fixture.' \
        "$fixture/state/reasoning-lone-thinking-spawn.json" 'Lone step thinking'
    seen() { rg -q "\"uuid\":\"$1\"" "$config/projects"; }
    # Keep a picture of the screen a scene gave up on.
    late() { evidence shot lone-failed >/dev/null 2>&1 || true; printf 'reasoning-row-scene: %s\n' "$1" >&2; exit 1; }
    # The turn waits after the command, and again while it thinks, until this
    # scene has shot the state before; a slow host then still shoots each one.
    release() { : >"$config/fixture-release.$1"; }
    evidence drive wait 'fixture-verified' --timeout 60 >/dev/null || late 'the command did not run'
    sleep 1
    shot lone-row
    release lone-think
    # The baseline draws no strip, so give the thought a few seconds either way.
    evidence drive wait 'working' --timeout 10 >/dev/null || true
    sleep 3
    shot lone-thinking-strip
    seen lone-answer-1 && late 'the answer landed before the thinking was shot'
    release lone-answer
    for _ in $(seq 40); do seen lone-answer-1 && break; sleep 1; done
    seen lone-answer-1 || late 'the answer did not land'
    # OCR may read "Finished at 15:34" as one target per word, so look for
    # the word on screen rather than wait for the phrase as one target.
    finished=false
    for _ in $(seq 20); do
        if evidence drive observe 2>/dev/null | grep -q 'Finished'; then finished=true; break; fi
        sleep 1
    done
    [ "$finished" = true ] || late 'the turn did not finish'
    sleep 1
    shot lone-answered
    # Opened: the command's detail, above the thought.
    click_row 'fixture.verified'
    shot lone-answered-open
    printf '%s\n' 'Captured a lone step before, during and after the thinking that follows it.'
    exit 0
fi

# Two commands, one left running in the background; it ends while four more
# run, and Claude Code tells of it twice: as it ends and as the news reaches
# the model. Captures the finished turn collapsed, then its work opened.
if [ "$scene" = settled-notices ]; then
    cp "$here/reasoning-row-scene/settled-notices.jsonl" "$config/fixture-frames.jsonl.next"
    mv "$config/fixture-frames.jsonl.next" "$config/fixture-frames.jsonl"
    evidence cli project open "$fixture/home/project" >/dev/null
    spawn_scene claude haiku 'Fixture: test the device crate.' \
        "$fixture/state/reasoning-settled-notices-spawn.json" 'Settled notices'
    evidence drive wait 'crate is clean' --timeout 90 >/dev/null || {
        evidence shot settled-notices-failed >/dev/null 2>&1 || true
        printf '%s\n' 'reasoning-row-scene: the answer did not land' >&2
        exit 1
    }
    sleep 2
    scroll_top
    shot settled-notices-collapsed
    # The first group's header: the only one once the notices join the work.
    click_row '\bRan [0-9]+ commands\b'
    find_row 'cargo fmt|device --test|Build the device' >/dev/null || true
    shot settled-notices-expanded
    click_row '\bRan [0-9]+ commands\b'
    printf '%s\n' 'Captured a finished turn whose background command ended mid-work.'
    exit 0
fi

# A subagent whose only work so far is a thought with nothing to read, opened
# from the lead's transcript.
if [ "$scene" = hidden-subagent ]; then
    cp "$here/reasoning-row-scene/hidden-subagent.jsonl" "$config/fixture-frames.jsonl.next"
    mv "$config/fixture-frames.jsonl.next" "$config/fixture-frames.jsonl"
    evidence cli project open "$fixture/home/project" >/dev/null
    spawn_scene claude haiku 'Fixture: map the worktree with a scout.' \
        "$fixture/state/reasoning-hidden-subagent-spawn.json" 'Thinking scout'
    ready=false
    for _ in $(seq 30); do
        if rg -q '"uuid":"hidden-scout-1-thought"' "$config/projects"; then ready=true; break; fi
        sleep 1
    done
    [ "$ready" = true ] || { printf '%s\n' 'reasoning-row-scene: the scout did not start' >&2; exit 1; }
    sleep 2
    click_row 'Fixture scout'
    sleep 2
    shot hidden-subagent-thinking
    printf '%s\n' 'Captured a subagent that has only thought so far.'
    exit 0
fi

# Subagents still working after the lead has answered, beside a finished one
# and an older background command: the transcript keeps one activity
# indicator.
if [ "$scene" = agents ]; then
    cp "$here/reasoning-row-scene/agents.jsonl" "$config/fixture-frames.jsonl.next"
    mv "$config/fixture-frames.jsonl.next" "$config/fixture-frames.jsonl"
    evidence cli project open "$fixture/home/project" >/dev/null
    spawn_scene claude haiku 'Fixture: start the reviewers and wait for the receipt.' \
        "$fixture/state/reasoning-agents-spawn.json" 'Agents at work'
    ready=false
    for _ in $(seq 30); do
        if rg -q '"uuid":"agents-answer-1"' "$config/projects"; then ready=true; break; fi
        sleep 1
    done
    [ "$ready" = true ] || { printf '%s\n' 'reasoning-row-scene: the lead did not answer' >&2; exit 1; }
    sleep 3
    scroll_top
    shot agents-idle
    printf '%s\n' 'Captured subagents working after the lead answered.'
    exit 0
fi

# Generic tool cards opened to their input and output: a call to a tool
# Claude Code doesn't have, an MCP call with list and multi-line arguments
# that returns JSON, and a command the harness blocked. Both failures arrive
# wrapped in Claude Code's <tool_use_error> tags. The turn ends with a call
# Auto mode denied, whose input the permissions card shows.
if [ "$scene" = tool-cards ]; then
    cp "$here/reasoning-row-scene/tool-cards.jsonl" "$config/fixture-frames.jsonl.next"
    mv "$config/fixture-frames.jsonl.next" "$config/fixture-frames.jsonl"
    evidence cli project open "$fixture/home/project" >/dev/null
    spawn_scene claude haiku 'Fixture: reply to the lead.' \
        "$fixture/state/reasoning-tool-cards-spawn.json" 'Tool cards'
    ready=false
    for _ in $(seq 30); do
        if rg -q '"uuid":"cards-answer-1"' "$config/projects"; then ready=true; break; fi
        sleep 1
    done
    [ "$ready" = true ] || { printf '%s\n' 'reasoning-row-scene: the tool cards did not finish' >&2; exit 1; }
    sleep 3
    scroll_top
    shot tool-cards-closed
    # Open the lowest first, so the rows above it stay where they were read.
    click_row 'sleep 30|Wait for the lead$'
    click_row 'search docs|search_docs'
    # OCR can split the header's words, so match the one word it keeps.
    click_row 'Tried'
    scroll_top
    shot tool-cards-open
    scroll_bottom
    shot tool-cards-open-end
    # Hovering a call's input offers it exactly as it was sent.
    scroll_top
    evidence drive hover "$(find_row 'good design')" >/dev/null
    sleep 1
    evidence shot tool-cards-input-hover
    # The footer names the denied call; it opens the permissions card.
    blocked=$(evidence drive --json observe | /usr/bin/python3 -c '
import json,sys
runs=[r for r in json.load(sys.stdin)["runs"] if "blocked" in r["text"].lower() and "bash" in r["text"].lower()]
if not runs: raise SystemExit("reasoning-row-scene: no denial in the footer")
r=max(runs,key=lambda r:r["y"])
print("{},{}".format(round(r["x"]+r["width"]/2),round(r["y"]+r["height"]/2)))
')
    evidence drive click "$blocked" >/dev/null
    sleep 1
    shot tool-cards-denial
    printf '%s\n' 'Captured the tool cards closed and open, and the denied call.'
    exit 0
fi

# Progress prose between tool calls, which the server sends as thinking
# blocks whose signature names them narration, beside an empty thought and
# two commands. The first narration's frame also lists it in
# narration_block_indexes; the second is known only by its signature.
if [ "$scene" = narration ]; then
    cp "$here/reasoning-row-scene/narration.jsonl" "$config/fixture-frames.jsonl.next"
    mv "$config/fixture-frames.jsonl.next" "$config/fixture-frames.jsonl"
    evidence cli project open "$fixture/home/project" >/dev/null
    spawn_scene claude haiku 'Fixture: find where the startup warning comes from.' \
        "$fixture/state/reasoning-narration-spawn.json" 'Startup warning'
    finished=false
    for _ in $(seq 30); do
        if rg -q '"uuid":"narration-answer-1"' "$config/projects"; then finished=true; break; fi
        sleep 1
    done
    [ "$finished" = true ] || { printf '%s\n' 'reasoning-row-scene: the narration turn did not finish' >&2; exit 1; }
    sleep 3
    scroll_top
    shot narration-finished
    printf '%s\n' 'Captured a finished turn with narration between its commands.'
    exit 0
fi

# A Codex turn of running tool, collaboration and event rows with a plan step
# in progress, held working for 40 seconds, then finished.
if [ "$scene" = plan ]; then
    [ -x "$fixture/bin/codex" ] && [ -d "$fixture/home/.codex" ] || {
        printf '%s\n' 'reasoning-row-scene: start with --codex tool-rows for plan' >&2
        exit 2
    }
    evidence cli project open "$fixture/home/project" >/dev/null
    printf '40\n' >"$fixture/home/.codex/fixture-plan"
    spawn_scene codex fixture-mini 'Plan fixture: work through the recorded rows.' \
        "$fixture/state/reasoning-plan-spawn.json" 'Plan at work'
    held_from=$SECONDS
    evidence drive wait 'Check the running items' --timeout 20 >/dev/null
    sleep 4
    scroll_top
    shot plan-working
    # The turn, already started, holds for the marker's 40 seconds; the
    # screen has no text unique to the finished turn, so wait out the hold.
    while ((SECONDS < held_from + 45)); do sleep 1; done
    sleep 2
    scroll_top
    shot plan-finished
    rm -f "$fixture/home/.codex/fixture-plan"
    printf '%s\n' 'Captured a working Codex turn with its plan, then finished.'
    exit 0
fi

if [ "$scene" = refresh-notices ]; then
    cp "$here/reasoning-row-scene/notices.jsonl" "$config/fixture-frames.jsonl.next"
    mv "$config/fixture-frames.jsonl.next" "$config/fixture-frames.jsonl"
    evidence cli project open "$fixture/home/project" >/dev/null
    spawn_scene claude haiku 'Fixture: inspect the recorded background notices.' \
        "$fixture/state/reasoning-refresh-notices-spawn.json" 'Notice refresh'
    evidence drive wait prepared --timeout 10 >/dev/null
    scroll_top
    # The adapter uses the original Bash descriptions for known tasks. Match
    # those stable prefixes rather than the generic orphan-notice fallback.
    align_row 'Wait for k.?gather'
    shot refresh-notices-collapsed
    click_row 'Wait for k.?gather'
    # Native OCR can mix the leading icon into "Check" and separate filename
    # punctuation. Match the distinguishing words inside the title and body.
    click_row '\bpool result\b'
    find_row '\bsummary\b' >/dev/null
    shot refresh-command-notices-expanded
    click_row '\bpool result\b'
    click_row 'Wait for k.?gather'
    align_row 'casmi GPU jobs finishing'
    click_row 'casmi GPU jobs finishing'
    find_row 'MONITOR[ _]?END' >/dev/null
    shot refresh-monitor-expanded
    click_row 'casmi GPU jobs finishing'
    align_row 'Agent.*Review GPU'
    click_row 'Agent.*Review GPU'
    click_row 'Agent.*Review failed'
    find_row 'FAILED[ _]?REPORT[ _]?END' >/dev/null
    shot refresh-reports-expanded
    printf '%s\n' 'Captured notice folds, background outcomes, full monitor and finished/failed reports.'
    exit 0
fi

if [ "$scene" = coordination ]; then
    evidence cli project open "$fixture/home/project" >/dev/null
    cp "$here/reasoning-row-scene/coordination.jsonl" "$config/fixture-frames.jsonl.next"
    mv "$config/fixture-frames.jsonl.next" "$config/fixture-frames.jsonl"
    spawn_scene claude haiku 'Coordination fixture: review the recorded transcript controls.' \
        "$fixture/state/reasoning-row-scene-coordination-spawn.json" 'Coordination fixture rows'
    evidence drive wait ready --timeout 10 >/dev/null
    scroll_top
    shot rows-coordination-folded
    if text_visible '^Show tool call\b'; then
        # Each step is a card with its prompt or message folded in it.
        click_row '^Show full prompt\b'
        find_row 'PROMPT[ _]?END\b|invented' >/dev/null
        shot rows-coordination-prompt-expanded
        click_row '^Show less\b'
        scroll_top
        click_row '^Show tool call\b'
        find_row '^Input$' >/dev/null
        shot rows-coordination-tool-expanded
        # The raw input retains its own hover Copy action. The reviewer also
        # exercises it and Transcript in the live native handoff.
        click_row '^Hide tool call\b'
        click_row '^Show full message\b'
        find_row 'MESSAGE[ _]?END\b|concise report' >/dev/null
        shot rows-coordination-message-expanded
        click_row '^Show less\b'
    else
        # Each step is one row, whose detail - how it went and the way into
        # its agent, the prompt or message in full, then the tool call -
        # opens from the row or its menu, here the menu. OCR may read a fold's toggle as two
        # overlapping runs ("Show", "w full prompt"), so match its tail.
        # OCR can clip a row's leading verb into its own short run ("> Mes"),
        # so each row is also known by the part of its line only it shows.
        started='Started\b.*Fixture|\bgeneral-purpose\b'
        message='Message to\b.*Fixture|\bReview follow-up\b'
        row_detail "$started" 'Show details'
        click_row 'full prompt\b'
        find_row 'PROMPT[ _]?END\b|invented' >/dev/null
        shot rows-coordination-prompt-expanded
        click_row 'w less\b'
        find_row '^Input$' >/dev/null
        shot rows-coordination-tool-expanded
        row_detail "$started" 'Hide details'
        row_detail "$message" 'Show details'
        # A message short enough to show whole has no fold to open.
        folded=false
        if text_visible 'full message\b'; then
            click_row 'full message\b'
            folded=true
        fi
        find_row 'MESSAGE[ _]?END\b|concise report' >/dev/null
        shot rows-coordination-message-expanded
        if [ "$folded" = true ]; then click_row 'w less\b'; fi
        row_detail "$message" 'Hide details'
    fi
    scroll_bottom
    if text_visible '^Details$'; then
        # The baseline keeps a plain heading and separate Details button.
        click_row '^Details$'
    else
        # The report title and outcome are independent row cells. Match
        # the stable title; verify the original full body below.
        click_row 'Agent.*Review fixture'
    fi
    find_row 'REPORT[ _]?END\b|synthetic evidence' >/dev/null
    shot rows-report-expanded
    if text_visible '^Copy report$'; then
        # The report's own seventh line also starts with "Copy report", above
        # the button, so match the button's whole label.
        click_row '^Copy report$'
        copy_contains REPORT_END
    fi
    touch "$coordination_done"
    printf '%s\n' 'Captured coordination folds, raw call and delivered report.'
    exit 0
fi

if [ "$scene" = diagnostics ]; then
    evidence cli project open "$fixture/home/project" >/dev/null
    touch "$fixture/home/.codex/fixture-row-diagnostics"
    spawn_scene codex fixture-mini 'Diagnostic fixture: inspect the original synthetic failure.' \
        "$fixture/state/reasoning-row-scene-diagnostics-spawn.json" 'Diagnostic fixture rows'
    evidence drive wait details --timeout 10 >/dev/null
    scroll_top
    shot rows-diagnostic-collapsed
    click_row '^Details$'
    evidence drive wait 'fixture-original-diagnostic' --timeout 15 >/dev/null
    shot rows-diagnostic-expanded
    click_row '\bCopy\b'
    copy_contains fixture-original-diagnostic
    printf '%s\n' 'Captured original failure Details and verified private Copy details.'
    exit 0
fi

# A background agent's first report, which folds into the row that started
# it: a Claude agent's task notification, then Codex's second multi-agent
# version, whose launch rows are activity items with no tool call behind
# them. Start the session with --codex tool-rows.
if [ "$scene" = launch-report ]; then
    [ -x "$fixture/bin/codex" ] && [ -d "$fixture/home/.codex" ] || {
        printf '%s\n' 'reasoning-row-scene: start with --codex tool-rows for launch-report' >&2
        exit 2
    }
    evidence cli project open "$fixture/home/project" >/dev/null
    cp "$here/reasoning-row-scene/launch-report.jsonl" "$config/fixture-frames.jsonl.next"
    mv "$config/fixture-frames.jsonl.next" "$config/fixture-frames.jsonl"
    spawn_scene claude haiku 'Fixture: audit the settings page in the background.' \
        "$fixture/state/reasoning-launch-report-spawn.json" 'Launch report'
    evidence drive wait 'audit is back' --timeout 30 >/dev/null
    sleep 2
    scroll_top
    shot launch-report-claude
    click_row 'Started\b.*Settings auditor|Settings auditor'
    find_row 'LAUNCH[ _]?REPORT[ _]?END\b|Sync interval' >/dev/null
    shot launch-report-claude-open
    touch "$fixture/home/.codex/fixture-multi-agent-v2"
    spawn_scene codex fixture-mini 'Review the tool rows and check the docs links.' \
        "$fixture/state/reasoning-launch-report-codex.json" 'Codex reports'
    evidence drive wait 'Both reviews are back' --timeout 30 >/dev/null
    sleep 2
    scroll_top
    shot launch-report-codex
    click_row 'Started\b.*Arendt'
    shot launch-report-codex-open
    if text_visible '^Tool call\b'; then
        click_row '^Tool call\b'
        shot launch-report-codex-call
    fi
    printf '%s\n' 'Captured Claude and Codex launch rows holding their first report.'
    exit 0
fi

if [ "$scene" = web ]; then
    [ -x "$fixture/bin/codex" ] && [ -d "$fixture/home/.codex" ] || {
        printf '%s\n' 'reasoning-row-scene: start with --codex tool-rows for web' >&2
        exit 2
    }
    evidence cli project open "$fixture/home/project" >/dev/null
    touch "$fixture/home/.codex/fixture-web-rows"
    spawn_scene codex fixture-mini 'Web references: inspect synthetic search results.' \
        "$fixture/state/reasoning-row-scene-web-spawn.json" 'Web fixture rows'
    evidence drive wait ready --timeout 10 >/dev/null
    scroll_top
    shot rows-web-collapsed
    click_row 'earched'
    # A one-step group repeats the nested row title. Target the second
    # matching line, even when a narrow fade conceals the query itself.
    click_row 'earched' 1
    find_row '\b(Recorded|evidence)\b' >/dev/null
    shot rows-web-expanded
    touch "$web_done"
    printf '%s\n' 'Captured dedicated Codex web-search rows; coordination may run next.'
    exit 0
fi

if [ "$scene" = narrow ]; then
    [ -f "$wide_ready" ] && [ ! -e "$narrow_done" ] || {
        printf '%s\n' 'reasoning-row-scene: run wide once in this session before narrow' >&2
        exit 2
    }
    narrow_layout
    scroll_top
    shot reasoning-narrow-working
    expanded_shot reasoning-narrow-expanded
    tools_details narrow-
    touch "$narrow_done"
    printf '%s\n' 'Captured narrow reasoning and mixed tools; web may run next.'
    exit 0
fi

cp "$here/reasoning-row-scene/frames.jsonl" "$config/fixture-frames.jsonl.next"
mv "$config/fixture-frames.jsonl.next" "$config/fixture-frames.jsonl"
evidence cli project open "$fixture/home/project" >/dev/null
evidence cli --json agent spawn --provider claude --model haiku --surface chat \
    --repository "$fixture/home/project" --prompt 'Fixture: retry the permission probe and verify cleanup.' >"$initial_spawn"

# Open the new channel after the provider starts. Its sidebar label may
# already contain the prompt, depending on when title preparation finishes.
opened=false
for _ in 1 2 3 4 5 6 7 8; do
    sleep 3
    evidence drive hover 1,1 >/dev/null
    if evidence drive click 'New channel' >/dev/null 2>&1 ||
        evidence drive click 'Fixture:' >/dev/null 2>&1; then
        sleep 2
        opened=true
        break
    fi
done
[ "$opened" = true ] || { printf '%s\n' 'reasoning-row-scene: new channel was not visible' >&2; exit 1; }
# The baseline hides live text when collapsed, so wait on the provider's
# persisted command result rather than text that only the fixed row reveals.
ready=false
for _ in 1 2 3 4 5 6 7 8 9 10; do
    if rg -q '"uuid":"rows-running-1-ack"' "$config/projects"; then
        ready=true
        break
    fi
    sleep 2
done
[ "$ready" = true ] || { printf '%s\n' 'reasoning-row-scene: command stream did not finish' >&2; exit 1; }
# The live thought starts empty and stays that way for 40 seconds.
sleep 2
shot reasoning-active-empty
expanded_shot reasoning-expanded
# The baseline hides live text when collapsed. The fixed row shows the later
# latest-line delta while keeping the first line for completed thoughts.
sleep 44
shot reasoning-working
tools_details ""
outcome_details ""
touch "$wide_ready"
printf '%s\n' 'Captured wide reasoning, tools and outcomes; run narrow in this session.'
