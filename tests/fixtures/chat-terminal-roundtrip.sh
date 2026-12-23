# Steps for native-evidence pair at 1500x900. Both sides use the same chat.
set -Eeuo pipefail
trap 'evidence drive observe; evidence shot chat-terminal-roundtrip-failed' ERR

evidence env sh -c 'printf "1\n" >"$CLAUDE_CONFIG_DIR/fixture-first-turn-seconds"
    printf "The conversation is ready.\n" >"$CLAUDE_CONFIG_DIR/fixture-reply.md"'
channel=$(evidence cli --json channel spawn --repository '{fixture}/home/project' \
    --title 'Round trip' | jq -er '.data.channel.id')
agent=$(evidence cli --json agent spawn --provider claude --model haiku --surface chat \
    --channel "$channel" --repository '{fixture}/home/project' --wait \
    'Keep this conversation through the round trip.' | jq -er '.data.agent.id')

read_pane() {
    evidence env sqlite3 -readonly '{fixture}/data/cagents-development/workspace-model.sqlite3' \
        "SELECT p.kind, json_extract(a.record, '\$.session.Chat.launch.session_id')
         FROM panes p JOIN agents a ON a.id=p.id WHERE p.id='$agent';"
}

evidence drive wait 'Round trip' --timeout 30 >/dev/null
evidence drive click 'Open channel Round trip' >/dev/null
evidence drive wait 'The conversation' --timeout 30 >/dev/null
before=$(read_pane)
[[ $before == chat\|?* ]]

evidence drive click --button right 320,22 >/dev/null
evidence drive click 'to terminal' >/dev/null
evidence drive wait 'Resumed conversation' --timeout 30 >/dev/null
evidence env claude agents --json |
    jq -e --arg id "${before#*|}" 'any(.[]; .kind == "interactive" and .sessionId == $id)' >/dev/null
[[ $(read_pane) == terminal\|* ]]

evidence drive click --button right 320,22 >/dev/null
evidence drive click 'Switch to' >/dev/null
if [[ $SIDE == before ]]; then
    if ! evidence drive wait 'saved session' --timeout 3 >/dev/null 2>&1; then
        evidence drive click 1347,22 >/dev/null
    fi
    evidence drive wait 'saved session' --timeout 15 >/dev/null
else
    evidence drive wait 'Message' --timeout 30 >/dev/null
    evidence drive wait 'The conversation' --timeout 20 >/dev/null
    [[ $(read_pane) == "$before" ]]
    # Verify both the shared owner and the window's independent saved card.
    evidence env sh -c '
        db="$XDG_DATA_HOME/cagents-development/sessions.sqlite3"
        for attempt in $(seq 1 15); do
            if [ "$(sqlite3 -readonly "$db" "SELECT kind_tag FROM cards WHERE card_id = '\''$1'\''")" = chat ]; then
                exit 0
            fi
            sleep 1
        done
        exit 1
    ' check-window "$agent"
fi
evidence drive hover 700,400 >/dev/null
evidence shot chat-terminal-roundtrip
