#!/bin/bash
# Native evidence for removing an account that cagents made and that a chat ran
# on, using only the offline Codex `tool-rows` peer and invented accounts. Start
# with --codex tool-rows --height 900. A pair steps file can run
#   CAGENTS_EVIDENCE_TASK=$task "$tool/tests/fixtures/account-remove-scene.sh" WIDTH
# where WIDTH is the session's --width.
#
# One chat finishes a turn on the account, and stays open. Then:
#   question  the account's menu asks whether to remove it.
#   read      the account was removed and the chat is looked at again. A version
#             that wants the chat closed first has it closed, and resumed; it
#             ends there.
#   goes-on   the chat was sent another message.
set -euo pipefail
. "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
require_fixture_home CODEX_HOME "$CAGENTS_EVIDENCE_TASK/fixture/home/.codex"
width=${1:?usage: account-remove-scene.sh WIDTH}
case $width in *[!0-9]*) exit 2 ;; esac
here=$(cd "$(dirname "$0")" && pwd)
ne=${CAGENTS_EVIDENCE_COMMAND:-$here/../../scripts/native-evidence}
: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"
fixture=$CAGENTS_EVIDENCE_TASK/fixture
project=$fixture/home/project
key=66666666-7777-4888-8999-aaaaaaaaaaaa
managed=$fixture/data/cagents-development/accounts/codex/$key
require_fixture_home CODEX_HOME "$managed"
name=second.account.with.a.long.address@work.invalid

notes=${CAGENTS_EVIDENCE_NOTES:-$CAGENTS_EVIDENCE_TASK/scene-${SIDE:-side}-account-remove}
require_fixture_home CAGENTS_EVIDENCE_NOTES "$notes"
mkdir -p "$notes"
step() {
    echo "== $1" >&2
    "$ne" drive observe >"$notes/$1.txt" 2>&1 || :
}
shot() {
    sleep 1
    "$ne" shot "remove-$1"
    step "$1"
}
shows() {
    "$ne" drive observe 2>/dev/null | rg -F -- "$1" >/dev/null
}
locate() { # condition point, both Python over text, x, y, w, h
    "$ne" drive --json observe 2>/dev/null | python3 -I -c 'import json, sys
for run in json.load(sys.stdin)["runs"]:
    text, x, y, w, h = run["text"].strip(), run["x"], run["y"], run["width"], run["height"]
    if eval(sys.argv[1]):
        print(",".join("%d" % value for value in eval(sys.argv[2])))
        break' "$1" "$2" || :
}
ask() { # opens Accounts and asks to remove the account
    "$ne" drive key ctrl+shift+p >/dev/null
    sleep 1
    "$ne" drive type 'Open Accounts' >/dev/null
    sleep 1
    step palette
    "$ne" drive key Return >/dev/null
    "$ne" drive wait 'Add account' --timeout 15 >/dev/null
    sleep 2
    step accounts
    local row
    row=$(locate 'text.startswith("second.account") and x > 250' "$width - 45, y + h / 2")
    [ -n "$row" ] || { echo 'Could not find the account.' >&2; return 1; }
    "$ne" drive click "$row" >/dev/null
    "$ne" drive wait 'Remove account' --timeout 10 >/dev/null
    "$ne" drive click 'Remove account' >/dev/null
    "$ne" drive wait 'You can restore' --timeout 5 >/dev/null 2>&1 || :
    # The saved chats are counted meanwhile.
    sleep 3
}

for home in "$fixture/home/.codex" "$managed"; do
    "$ne" env sh -c 'set -e; mkdir -p "$1"; chmod 700 "$1"
        touch "$1/fixture-rollouts"
        # Codex stops an idle chat only once it has said that it has no goal.
        echo null >"$1/fixture-idle-goal.json"
        # Prompts are reported, so the messages show in the chat.
        touch "$1/fixture-user-items"
        now=$(date +%s)
        printf "{\"ordinaryUsageAllowed\":true,\"rateLimits\":{\"limitId\":\"codex\",\"planType\":\"plus\",\"primary\":{\"usedPercent\":5,\"windowDurationMins\":300,\"resetsAt\":%s},\"secondary\":{\"usedPercent\":40,\"windowDurationMins\":10080,\"resetsAt\":%s}}}\n" \
            "$((now + 4 * 3600))" "$((now + 3 * 86400))" >"$1/fixture-rate-limits.json"
        printf "%s" "{\"name\":\"Notes\",\"answer\":\"The notes cover the new account menu and two fixes.\",\"items\":[]}" >"$1/fixture-turn.json"' sh "$home"
done
"$ne" env sh -c 'echo first@invalid >"$1/fixture-account-email"
    echo "$3" >"$2/fixture-account-email"' sh "$fixture/home/.codex" "$managed" "$name"

"$ne" drive click "$((width - 33)),21" >/dev/null
"$ne" drive wait Projects --gone --timeout 20 >/dev/null || :
# Only a real sign-in makes such an account, so its folder is linked and the
# saved list then names it as cagents' own.
"$ne" cli account link codex "$managed" >/dev/null
"$ne" env python3 -I - "$managed" "$key" <<'PYTHON'
import os, re, sys
from pathlib import Path

home, key = sys.argv[1:]
path = Path(os.environ["XDG_CONFIG_HOME"]) / "cagents-development/accounts.toml"
text = path.read_text()
entries = [entry for entry in re.findall(r'(?ms)^\[\[account\]\]\n.*?(?=^\[|\Z)', text) if home in entry]
assert len(entries) == 1, text
old = re.search(r'(?m)^key = "([^"]+)"$', entries[0]).group(1)
entry = re.sub(r'(?m)^linked_home = .*\n', '', entries[0])
path.write_text(text.replace(entries[0], entry).replace(old, key))
PYTHON
for account in $("$ne" cli --json account list | jq -r '.data.accounts[] | select(.provider == "codex") | .id'); do
    "$ne" cli account info --account "$account" --refresh >/dev/null
done
"$ne" cli --json account list >"$notes/accounts.json"
"$ne" cli account default codex "$name" >/dev/null
"$ne" relaunch >/dev/null 2>&1 &
"$ne" drive wait Projects --timeout 60 >/dev/null
"$ne" cli project open "$project" >/dev/null
"$ne" cli channel spawn --repository "$project" --title 'Release notes' >/dev/null
"$ne" drive wait 'Open channel Release notes' --timeout 30 >/dev/null
"$ne" drive click 'Open channel Release notes' >/dev/null
"$ne" drive key ctrl+m >/dev/null
"$ne" drive wait 'Fixture Codex' --timeout 20 >/dev/null
"$ne" drive click 'Fixture Codex' >/dev/null
"$ne" drive wait 'Whichever its settings choose' --gone --timeout 20 >/dev/null
if shows 'Source control'; then "$ne" drive key alt+i >/dev/null; fi
"$ne" drive type 'Draft the release notes.' >/dev/null
"$ne" drive key Return >/dev/null
"$ne" drive wait 'two fixes' --timeout 45 >/dev/null
sleep 2
step chat

ask
shot question
confirm='Remove second.account'
if [ -n "$(locate '"Close this" in text or "open pane" in text' 'x, y')" ]; then
    "$ne" drive click Cancel >/dev/null
    "$ne" drive key Escape >/dev/null
    "$ne" drive click 'Open channel Release notes' >/dev/null
    sleep 1
    "$ne" drive click "$(locate '"two fixes" in text' 'x + w / 2, y + h / 2')" >/dev/null
    "$ne" drive key ctrl+w >/dev/null
    "$ne" drive wait 'two fixes' --gone --timeout 20 >/dev/null
    sleep 2
    ask
    confirm='Remove account'
    closed=1
fi
"$ne" drive click "$confirm" >/dev/null
"$ne" drive wait Archived --timeout 60 >/dev/null
sleep 2
step removed

if [ -n "${closed:-}" ]; then
    "$ne" drive key ctrl+shift+p >/dev/null
    sleep 1
    "$ne" drive type 'Resume chat' >/dev/null
    sleep 1
    "$ne" drive key Return >/dev/null
    "$ne" drive wait 'Resume Notes' --timeout 30 >/dev/null
    step resume
    "$ne" drive click 'Resume Notes' >/dev/null
    "$ne" drive key Return >/dev/null
    # There is no chat to go on with, only what this version says instead.
    sleep 8
    shot read
    exit 0
fi
"$ne" drive click 'Open channel Release notes' >/dev/null
"$ne" drive wait 'two fixes' --timeout 30 >/dev/null
sleep 4
shot read
"$ne" drive click "$(locate '"two fixes" in text' 'x + w / 2, y + h / 2')" >/dev/null
"$ne" drive type 'Add the upgrade steps.' >/dev/null
"$ne" drive key Return >/dev/null
sleep 12
shot goes-on
