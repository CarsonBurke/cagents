# Steps for native-evidence pair at 1500x900. Both sides use the same chat.
set -euo pipefail
trap 'evidence drive observe; evidence shot chat-terminal-roundtrip-failed' ERR

evidence env sh -c 'printf "1\n" >"$CLAUDE_CONFIG_DIR/fixture-first-turn-seconds"
    printf "The conversation is ready.\n" >"$CLAUDE_CONFIG_DIR/fixture-reply.md"
    printf "cpu=18,memory=42,disk=57\n" >"$CAGENTS_EVIDENCE_FIXTURE/device-stats"'
evidence cli project open '{fixture}/project' >/dev/null
channel=$(evidence cli --json channel spawn --repository '{fixture}/project' \
    --title 'Round trip' | jq -er '.data.channel.id')
agent=$(evidence cli --json agent spawn --provider claude --model haiku --surface chat \
    --channel "$channel" --repository '{fixture}/project' --wait \
    'Keep this conversation through the round trip.' | jq -er '.data.agent.id')

read_pane() {
    evidence env sqlite3 -readonly '{fixture}/data/cagents-development/workspace-model.sqlite3' \
        "SELECT p.kind, json_extract(a.record, '\$.session.Chat.launch.session_id')
         FROM panes p JOIN agents a ON a.id=p.id WHERE p.id='$agent';"
}

evidence drive wait 'Round trip' --timeout 30 >/dev/null
evidence drive click 'Round trip' >/dev/null
evidence drive wait 'conversation is ready' --timeout 30 >/dev/null
before=$(read_pane)
[[ $before == chat\|?* ]]

evidence drive click --button right 320,22 >/dev/null
evidence drive click 'Open in terminal' >/dev/null
evidence drive wait 'Resumed conversation' --timeout 30 >/dev/null
evidence env claude agents --json |
    jq -e --arg id "${before#*|}" 'any(.[]; .kind == "interactive" and .sessionId == $id)' >/dev/null
[[ $(read_pane) == terminal\|* ]]

evidence drive click --button right 320,22 >/dev/null
evidence drive click 'Switch to native chat' >/dev/null
if [[ $SIDE == before ]]; then
    evidence drive click 1347,22 >/dev/null
    evidence drive wait "confirm its saved session" --timeout 15 >/dev/null
else
    evidence drive wait 'conversation is ready' --timeout 30 >/dev/null
    [[ $(read_pane) == "$before" ]]
fi
evidence drive hover 700,400 >/dev/null
evidence shot chat-terminal-roundtrip
