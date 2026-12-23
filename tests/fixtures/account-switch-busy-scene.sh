#!/bin/bash
# Native evidence for an automatic account switch that meets a busy daemon,
# using only the offline Codex `tool-rows` peer and two fixture account homes.
# Start with --codex tool-rows. Prepare a new task once: start a side, run
# this as `prepare`, stop, then save-seed, so the linked second account and
# automatic routing are present when the app starts. Then, in each session:
#   CAGENTS_EVIDENCE_TASK=$task tests/fixtures/account-switch-busy-scene.sh wide
# (or `narrow`, in a session started with --width 900). A pair steps file can
# run it with "$tool/tests/fixtures/account-switch-busy-scene.sh".
#
# The scene starts a conversation on the primary account, reports that account
# limited, keeps the daemon busy (see "An automatic account switch" in
# docs/fixtures.md), sends, and captures the card once the switch is refused.
# It then sends again, frees the daemon while that retry waits, and
# captures where the message went. With VARIANT=exit, the
# conversation's own Codex process exits during the wait instead, and the
# scene ends at the refusal. VARIANT=exclusive has the daemon busy before the
# switch has even reached it.
# VARIANT=diverged leaves the daemon free, but gives the other account a
# different copy of the conversation's history, so the daemon refuses the
# switch for that reason before changing anything; the scene then removes the
# copy and sends again. VARIANT=late introduces a conflict during shutdown,
# after the copy was staged, and verifies the draft and source account.
# VARIANT=late-stopped also refuses the original account's resume and asks a
# side question while the pane is stopped. With CANCEL=1, the person cancels
# the waiting send instead of waiting for the refusal (with VARIANT=exclusive,
# before the switch has reached the daemon at all); the scene checks that the
# message stays in the composer, frees the daemon and sends it again.
set -euo pipefail
. "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
require_fixture_home CLAUDE_CONFIG_DIR "$CAGENTS_EVIDENCE_TASK/fixture/home/.claude"
require_fixture_home CODEX_HOME "$CAGENTS_EVIDENCE_TASK/fixture/home/.codex"
scene=${1:?usage: account-switch-busy-scene.sh prepare|wide|narrow}
case $scene in prepare|wide|narrow) ;; *) exit 2 ;; esac
here=$(cd "$(dirname "$0")" && pwd)
ne=${CAGENTS_EVIDENCE_COMMAND:-$here/../../scripts/native-evidence}
: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"
alternate=alt-codex

limits() { # HOME-relative Codex home, allowed true|false
    "$ne" env sh -c 'used=5
        if [ "$2" = false ]; then used=100; fi
        printf "{\"ordinaryUsageAllowed\":%s,\"rateLimits\":{\"limitId\":\"codex\",\"planType\":\"free\",\"primary\":{\"usedPercent\":%s,\"windowDurationMins\":300,\"resetsAt\":%s}}}\n" \
            "$2" "$used" "$(($(date +%s) + 3600))" >"$HOME/$1/fixture-rate-limits.json"' sh "$1" "$2"
}

if [ "$scene" = prepare ]; then
    for home in .codex "$alternate"; do
        "$ne" env sh -c 'set -e; mkdir -p "$HOME/$1"; chmod 700 "$HOME/$1"
            touch "$HOME/$1/fixture-rollouts"; echo 1 >"$HOME/$1/fixture-turn-pause"' sh "$home"
        limits "$home" true
    done
    "$ne" env sh -c 'echo first@invalid >"$HOME/.codex/fixture-account-email"
        echo second@invalid >"$HOME/$1/fixture-account-email"' sh "$alternate"
    "$ne" cli account link codex "~/$alternate"
    "$ne" cli account default codex automatic
    # Record each login and its allowance before the seed is saved.
    for account in $("$ne" cli --json account list | jq -r '.data.accounts[] | select(.provider == "codex") | .id'); do
        "$ne" cli account info --account "$account" --refresh
    done
    exit 0
fi

# Each step leaves the located text beside the shots, so a failed run says
# where it stopped.
notes=${CAGENTS_EVIDENCE_NOTES:-$CAGENTS_EVIDENCE_TASK/scene-${SIDE:-side}-$scene${VARIANT:+-$VARIANT}}
require_fixture_home CAGENTS_EVIDENCE_NOTES "$notes"
mkdir -p "$notes"
step() {
    echo "== $1" >&2
    "$ne" drive observe >"$notes/$1.txt" 2>&1 || :
}
shot() {
    "$ne" drive hover 1,1 >/dev/null
    sleep 1
    "$ne" shot "$scene${VARIANT:+-$VARIANT}-$1"
    step "$1"
}
locate() { # regex -> centre of the last matching text run
    "$ne" drive observe 2>/dev/null |
        sed -nE "/$1/s/^ *\[t[0-9]+\] +([0-9]+), +([0-9]+) +([0-9]+)x([0-9]+).*/\1 \2 \3 \4/p" |
        tail -1 | awk '{printf "%d,%d", $1 + $3 / 2, $2 + $4 / 2}'
}
composer() {
    local at attempt
    for attempt in 1 2 3; do
        at=$(locate 'Message|Now list|questions')
        # OCR can miss the placeholder; the composer's + stays beside it.
        [ -n "$at" ] || at=$("$ne" drive observe 2>/dev/null |
            sed -nE '/ +\+$/s/^ *\[t[0-9]+\] +([0-9]+), +([0-9]+) +([0-9]+)x([0-9]+).*/\1 \2 \3 \4/p' |
            awk '$2 > 700' | tail -1 | awk '{printf "%d,%d", $1 + 75, $2 + $4 / 2}')
        [ -n "$at" ] && break
        sleep 1
    done
    [ -n "$at" ] || { echo 'Could not locate the native chat composer.' >&2; return 1; }
    "$ne" drive click "$at" >/dev/null
}
hold() { # Keep the daemon busy as a long operation does.
    if [ "${VARIANT:-}" != exclusive ]; then
        # From the moment the switch arrives, so it waits in the daemon.
        "$ne" env sh -c 'touch "$HOME/.cagents-fixture-hold-switch"'
        return
    fi
    # From now on, so even the switch's handshake waits. The preflight's own
    # client gives up after a few seconds; the daemon keeps holding its
    # admission until the marker goes.
    "$ne" env sh -c 'echo exclusive >"$HOME/.cagents-fixture-hold-preflight"'
    "$ne" cli daemon preflight >/dev/null 2>&1 || :
}
release() {
    "$ne" env sh -c 'rm -f "$HOME/.cagents-fixture-hold-preflight" "$HOME/.cagents-fixture-hold-switch"'
}
trap release EXIT
refresh() { # Ask the app to check the system Codex account again now.
    local at
    "$ne" cli account info --account codex/system --refresh | rg 'Limited'
    # The status bar names the account at its left end. Its menu lists every
    # account, and the row of the system one opens that one's details.
    at=$(locate 'left ·|Out of usage')
    [ -n "$at" ] || { echo 'Could not locate the account in the status bar.' >&2; return 1; }
    "$ne" drive click "$at" >/dev/null
    "$ne" drive wait "Codex's own login" --timeout 10 >/dev/null
    "$ne" drive click "Codex's own login" >/dev/null
    "$ne" drive wait 'All accounts' --timeout 10 >/dev/null
    step refresh-open
    # The check button sits just right of the account's plan chip.
    at=$("$ne" drive observe 2>/dev/null |
        sed -nE '/ Free$/s/^ *\[t[0-9]+\] +([0-9]+), +([0-9]+) +([0-9]+)x([0-9]+).*/\1 \2 \3 \4/p' |
        head -1 | awk '{printf "%d,%d", $1 + $3 + 21, $2 + $4 / 2}')
    [ -n "$at" ] || { echo 'Could not locate the account check button.' >&2; return 1; }
    "$ne" drive click "$at" >/dev/null
    if ! "$ne" drive wait 'Out of usage' --timeout 12 >/dev/null 2>&1 &&
        ! "$ne" drive wait '0% left' --timeout 5 >/dev/null; then
        step refresh-failed
        return 1
    fi
    sleep 1
    step limited
    "$ne" drive key Escape >/dev/null
}
diverge() { # Give the other account a different copy of each rollout.
    "$ne" env sh -c 'set -e; cd "$HOME/.codex"
        find sessions -type f -name "*.jsonl" | while IFS= read -r rollout; do
            mkdir -p "$HOME/$1/${rollout%/*}"
            printf "{\"fixture\":\"diverged\"}\n" >"$HOME/$1/$rollout"
        done' sh "$alternate"
}
converge() { # Remove those copies, so the switch can copy the history.
    "$ne" env sh -c 'set -e; cd "$HOME/.codex"
        find sessions -type f -name "*.jsonl" | while IFS= read -r rollout; do
            rm -f "$HOME/$1/$rollout"
        done' sh "$alternate"
}
peer_exits() { # End the conversation's own Codex process on the first account.
    "$ne" env sh -c 'for pid in $(pgrep -f "[c]odex-tool-rows[.]py .*--listen"); do
        tr "\0" "\n" </proc/$pid/environ | grep -qx "CODEX_HOME=$HOME/.codex" && kill "$pid"
    done; :'
}

project=$CAGENTS_EVIDENCE_TASK/fixture/home/project
"$ne" cli project open "$project" >/dev/null
"$ne" cli channel spawn --repository "$project" --title 'Account switching fixture' >/dev/null
"$ne" drive wait switching --timeout 30 >/dev/null
"$ne" drive click switching >/dev/null
"$ne" drive key ctrl+m >/dev/null
"$ne" drive wait 'Fixture Codex' --timeout 20 >/dev/null
"$ne" drive click 'Fixture Codex' >/dev/null
"$ne" drive wait 'Whichever its settings choose' --gone --timeout 20 >/dev/null
if "$ne" drive observe 2>/dev/null | rg -F 'Source control' >/dev/null; then
    "$ne" drive key alt+i >/dev/null
fi
step draft
composer
"$ne" drive type 'Summarize the project layout.' >/dev/null
# The model chooser can still hold focus after the pick, so the message
# lands in its search instead; close it and type into the composer.
if "$ne" drive observe 2>/dev/null | rg -F 'No model matches' >/dev/null; then
    "$ne" drive key Escape >/dev/null
    "$ne" drive wait 'No model matches' --gone --timeout 10 >/dev/null
    composer
    "$ne" drive type 'Summarize the project layout.' >/dev/null
fi
"$ne" drive key Return >/dev/null
if ! "$ne" drive wait 'Done' --timeout 45 >/dev/null; then
    # Keep what the window showed, so an unsent first turn can be told
    # from one the peer never finished.
    step first-turn-missing
    echo "The first turn never finished; see $notes/first-turn-missing.txt" >&2
    exit 1
fi
sleep 2
shot first-turn

# The conversation's account is now out of usage; the other is available.
limits .codex false
refresh

composer
"$ne" drive type 'Now list the open questions.' >/dev/null
if [[ ${VARIANT:-} == late || ${VARIANT:-} == late-stopped ]]; then
    "$ne" env sh -c 'touch "$HOME/.codex/fixture-fail-handoff-on-close"
        for account in .codex "$1"; do
            touch "$HOME/$account/fixture-resume-audit"
            printf "[]\n" >"$HOME/$account/fixture-turn-audit.json"
        done' sh "$alternate"
    if [ "$VARIANT" = late-stopped ]; then
        "$ne" env sh -c ': > "$HOME/.codex/fixture-refuse-thread-resume"'
    fi
    "$ne" drive key Return >/dev/null
    if [ "$VARIANT" = late-stopped ]; then
        "$ne" drive wait 'did not start' --timeout 30 >/dev/null
        "$ne" env sh -c 'test -s "$HOME/.codex/fixture-refuse-thread-resume"'
    elif [ "${SIDE:-after}" = before ]; then
        sleep 8
    else
        for attempt in $(seq 1 30); do
            if "$ne" env test -s "$CAGENTS_EVIDENCE_TASK/fixture/home/.codex/fixture-resume-audit"; then
                break
            fi
            sleep 1
        done
    fi
    "$ne" env sh -c 'set -e
        test ! -e "$HOME/.codex/fixture-fail-handoff-on-close"
        grep -R -F fixture_shutdown "$HOME/.codex/sessions" >/dev/null
        grep -R -F fixture_conflict "$HOME/$1/sessions" >/dev/null
        test ! -s "$HOME/$1/fixture-resume-audit"
        for account in .codex "$1"; do
            test "$(cat "$HOME/$account/fixture-turn-audit.json")" = "[]"
        done' sh "$alternate"
    if [ "$VARIANT" = late-stopped ]; then
        composer
        "$ne" drive key ctrl+a >/dev/null
        "$ne" drive type '/btw Keep the draft?' >/dev/null
        "$ne" drive key Return >/dev/null
        shot side-question-draft
        exit 0
    fi
    shot late-publication
    if [ "${SIDE:-after}" = before ]; then
        "$ne" env sh -c 'test ! -s "$HOME/.codex/fixture-resume-audit"'
        "$ne" drive wait Reconnect --timeout 5 >/dev/null
    else
        "$ne" env python3 -c '
import json
from pathlib import Path

home = Path.home() / ".codex"
history, = (home / "sessions").rglob("turn-*.json")
saved = json.loads(history.read_text())
resumed = (home / "fixture-resume-audit").read_text().splitlines()
assert resumed.count(saved["thread"]) == 1, resumed
# Reading the restored transcript can also load its child conversation.
assert set(resumed) <= {saved["thread"], saved["child"]}, resumed
'
        "$ne" drive wait Reconnect --gone --timeout 5 >/dev/null
    fi
    "$ne" drive wait questions --timeout 5 >/dev/null
    exit 0
fi
if [ "${VARIANT:-}" = diverged ]; then
    # Nothing holds the daemon, so its refusal arrives at once.
    diverge
    "$ne" drive key Return >/dev/null
    sleep 5
    shot refused
    # Open the report's details, which carry the daemon's own reason.
    at=$(locate 'Details')
    [ -n "$at" ] || { echo 'Could not locate the report details.' >&2; exit 1; }
    "$ne" drive click "$at" >/dev/null
    shot refused-details
    converge
    composer
    "$ne" drive key Return >/dev/null
    sleep 15
    shot sent-again
    exit 0
fi
hold
"$ne" drive key Return >/dev/null
sleep 5
shot waiting
if [ -n "${CANCEL:-}" ]; then
    at=$(locate ' Cancel$')
    [ -n "$at" ] || { echo 'Could not locate the waiting send'"'"'s Cancel.' >&2; exit 1; }
    "$ne" drive click "$at" >/dev/null
    "$ne" drive wait 'Moving this conversation' --gone --timeout 10 >/dev/null
    "$ne" drive wait 'Cancelling' --gone --timeout 10 >/dev/null
    sleep 1
    shot cancelled
    # The message is back in the composer, with nothing reported.
    "$ne" drive wait questions --timeout 5 >/dev/null
    if "$ne" drive observe 2>/dev/null | rg "wasn.t sent|already moved" >/dev/null; then
        step cancel-reported
        echo 'The cancelled send was reported.' >&2
        exit 1
    fi
    # And editable: a word typed at its end goes out with it.
    release
    composer
    "$ne" drive key End >/dev/null
    "$ne" drive type ' Briefly.' >/dev/null
    "$ne" drive key Return >/dev/null
    sleep 15
    shot sent-after-cancel
    exit 0
fi
# The switch waits at the gate for its 35 second deadline.
if [ "${VARIANT:-}" = exit ]; then
    peer_exits
fi
sleep 38
shot refused
[ "${VARIANT:-}" = exit ] && exit 0

# Send again while the daemon is still busy: the retry waits in turn.
composer
"$ne" drive key Return >/dev/null
sleep 5
shot retry-waiting
release
sleep 15
shot sent-again
