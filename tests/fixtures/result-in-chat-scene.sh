#!/bin/bash
# A Claude conversation whose answers show the result of their work, for
# native evidence of the pictures in an answer and of what stays in view when
# an exchange folds.
#
# Run from a checkout on the build host, with CAGENTS_EVIDENCE_TASK naming a
# scripts/native-evidence task (see "Native evidence" in docs/development.md),
# inside a ready session:
#
#   scripts/native-evidence start after --width 1400
#   tests/fixtures/result-in-chat-scene.sh [PREFIX]
#   scripts/native-evidence stop
#
# Each question gets one answer, shot as PREFIX-NAME once it shows:
#
#   pair       before and after as Markdown images, side by side where there is
#              room; start the session narrow for them one above the other
#   gone       one of the two isn't on this computer
#   linked     the picture is only named by its path; a path that isn't there
#              is named too, which adds nothing
#   committed  a picture as a pull request embeds it, from the project's own
#              history
#   changed    the file was written again after the answer
#   folded     an answer, then background work ending twice, then the next
#              questions, which let it fold once a long answer has pushed it
#              out of view
set -u
. "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
require_fixture_home CLAUDE_CONFIG_DIR "$CAGENTS_EVIDENCE_TASK/fixture/home/.claude"

here=$(cd "$(dirname "$0")" && pwd)
ne=$here/../../scripts/native-evidence
: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"
prefix=${1:-result}
fixture=$CAGENTS_EVIDENCE_TASK/fixture
config=$fixture/home/.claude
project=$fixture/home/invoices
shots=$fixture/home/shots

log() { printf '== %s result %s\n' "$(date +%T)" "$*"; }
repo() { GIT_CONFIG_GLOBAL=/dev/null git -C "$project" -c user.name=Fixture -c user.email=fixture@example.invalid "$@"; }
shows() { "$ne" drive observe 2>/dev/null | grep -qE -- "$1"; }
# Waits until the answer matching $1 shows, then shoots it as $2.
shot() {
    for _ in $(seq 15); do
        "$ne" drive hover 1,1 >/dev/null 2>&1
        shows "$1" && break
        sleep 1
    done
    sleep 2
    "$ne" shot "$prefix-$2" >/dev/null && log "shot $2" || log "shot failed: $2"
}
# Asks $1, answered by the Markdown on stdin.
ask() {
    cat >"$config/fixture-reply.md"
    "$ne" cli agent send "$agent" "$1" >/dev/null 2>&1 || log "not sent: $1"
    sleep 3
}

mkdir -p "$config" "$project" "$shots"
cp "$here"/result-in-chat-scene/invoices-*.png "$shots"
if [ ! -d "$project/.git" ]; then
    GIT_CONFIG_GLOBAL=/dev/null git init --quiet --initial-branch=main "$project"
    mkdir "$project/pr-screenshots"
    cp "$shots"/*.png "$project/pr-screenshots"
    repo add -A && repo commit --quiet --message 'Pictures of the overdue column'
    repo rm --quiet -r pr-screenshots && repo commit --quiet --allow-empty --message 'Overdue invoices'
    repo remote add origin https://github.com/example/invoices.git
fi
pictures=$(repo rev-parse HEAD~1)
hosted=https://github.com/example/invoices/blob/$pictures/pr-screenshots
pair="Invoices now show how many days they are overdue, and the overdue ones come first.

| Before | After |
| --- | --- |
| ![Before]($shots/invoices-before.png) | ![After]($shots/invoices-after.png) |"

printf '%s\n' "$pair" >"$config/fixture-reply.md"
# The first turn ends as the later ones do, so the next question isn't queued behind it.
printf '%s\n' 1 >"$config/fixture-first-turn-seconds"
"$ne" cli project open "$project" >/dev/null 2>&1 || log 'project open failed'
sleep 2
# Opens the channel whose title starts with $1 once the sidebar lists it.
open_channel() {
    local row
    row=$("$ne" drive observe 2>/dev/null | grep -E "Open channel $1" | head -1 |
        sed -E 's/^ *\[[at][0-9]+\] +([0-9]+), +([0-9]+) +([0-9]+)x([0-9]+).*/\1 \2 \3 \4/' |
        awk '{printf "%d,%d", $1 + $3 / 2, $2 + $4 / 2}')
    [ -n "$row" ] && "$ne" drive click "$row" >/dev/null 2>&1
}
agent=$("$ne" cli --json agent spawn --provider claude --model haiku --surface chat \
    --repository "$project" --prompt 'Show overdue invoices first, with how late they are' |
    jq -r '.data.agent.id // .data.session.id // .data.id')
opened=
for _ in $(seq 20); do
    sleep 3
    "$ne" drive hover 1,1 >/dev/null 2>&1
    open_channel 'Show overdue' || continue
    sleep 2
    shows 'how many days they are overdue' && { opened=1; break; }
done
[ -n "$opened" ] || { "$ne" shot "$prefix-did-not-open" >/dev/null 2>&1; log 'the conversation did not open'; exit 1; }
shot 'how many days' pair

ask 'And on the archive page?' <<REPLY
The archive page shows them the same way.

![Before]($shots/archive-before.png)

![After]($shots/invoices-after.png)
REPLY
shot 'archive page shows' gone

ask 'Where is the picture?' <<REPLY
It is \`$shots/invoices-after.png\`. I deleted \`$shots/old.png\`, and \`/images/logo.png\` still answers 404.
REPLY
shot 'still answers 404' linked

ask 'Open a pull request' <<REPLY
The pull request is open, with this picture of the change.

| Before | After |
| --- | --- |
| ![Before]($hosted/invoices-before.png?raw=true) | ![After]($hosted/invoices-after.png?raw=true) |
REPLY
shot 'pull request is open' committed

ask 'Show it once more' <<<"$pair"
sleep 3
cp "$here/result-in-chat-scene/invoices-before.png" "$shots/invoices-after.png"
shot 'Changed after this message' changed

ended() {
    jq -cn --arg id "$1" --arg said "$2" '
        {type: "user", uuid: ($id + "-@TURN@"), origin: {kind: "task-notification"}, message: {role: "user", content:
            ("<task-notification>\n<task-id>" + $id + "</task-id>\n<status>completed</status>\n<summary>Background command \"Run the export tests\" completed (exit code 0)</summary>\n</task-notification>")}},
        {type: "assistant", uuid: ($id + "-said-@TURN@"), message: {id: ($id + "-said-@TURN@"), role: "assistant", content: [{type: "text", text: $said}]}}'
}
jq -cn '
    {type: "assistant", uuid: "look-@TURN@", message: {id: "look-@TURN@", role: "assistant", content: [{type: "tool_use", id: "look-tool-@TURN@", name: "Bash", input: {command: "npm test", description: "Run the invoice tests"}}]}},
    {type: "user", uuid: "looked-@TURN@", message: {role: "user", content: [{type: "tool_result", tool_use_id: "look-tool-@TURN@", content: "42 passed"}]}},
    {type: "assistant", uuid: "answer-@TURN@", message: {id: "answer-@TURN@", role: "assistant", content: [{type: "text", text: "The export has the new column too, after the amount. All 42 invoice tests pass."}]}}' >"$config/fixture-frames.jsonl"
ended first 'One suite is still running.' >>"$config/fixture-frames.jsonl"
ask 'Add it to the export as well' <<<'Nothing new.'
sleep 4
rm -f -- "$config/fixture-frames.jsonl"
# An exchange folds only while it is out of view, so a long answer takes it
# there, and the next question lets it fold.
ask 'What else changed?' < <(printf -- '- Invoice page %s\n' $(seq 40))
ask 'Thanks' <<<'Glad to help.'
for _ in $(seq 30); do
    # Rows out of view are listed too, so its place tells whether it shows.
    y=$("$ne" drive observe 2>/dev/null | grep 'Add it to the export' | tail -1 |
        sed -nE 's/^ *\[[at][0-9]+\] +-?[0-9]+, +(-?[0-9]+) .*/\1/p')
    [ "${y:-0}" -gt 60 ] && break
    "$ne" drive scroll --at 660,400 v -- -3 >/dev/null 2>&1
    sleep 0.5
done
log "asked at ${y:-nowhere}"
shot 'Add it to the export' folded
log done
