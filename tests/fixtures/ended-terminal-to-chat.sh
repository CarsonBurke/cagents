# Steps for native-evidence pair at 1500x900: an agent exits in its terminal,
# its details panel is closed, and the terminal is then switched to chat.
set -Eeuo pipefail
trap 'evidence drive observe; evidence shot ended-terminal-to-chat-failed' ERR

evidence env sh -c 'printf "1\n" >"$CLAUDE_CONFIG_DIR/fixture-first-turn-seconds"
    printf "The conversation is ready.\n" >"$CLAUDE_CONFIG_DIR/fixture-reply.md"'
channel=$(evidence cli --json channel spawn --repository '{fixture}/home/project' \
    --title 'Ended terminal' | jq -er '.data.channel.id')
agent=$(evidence cli --json agent spawn --provider claude --model haiku --surface chat \
    --channel "$channel" --repository '{fixture}/home/project' --wait \
    'Keep this conversation after the terminal ends.' | jq -er '.data.agent.id')

# Each open pane's kind, with the conversation a chat is on.
read_panes() {
    evidence env sqlite3 -readonly '{fixture}/data/cagents-development/workspace-model.sqlite3' \
        "SELECT kind, provider_session FROM panes ORDER BY 1, 2;"
}

evidence drive wait 'Ended terminal' --timeout 30 >/dev/null
evidence drive click 'Open channel Ended terminal' >/dev/null
evidence drive wait 'The conversation' --timeout 30 >/dev/null
session=$(evidence env sqlite3 -readonly '{fixture}/data/cagents-development/workspace-model.sqlite3' \
    "SELECT json_extract(record, '\$.session.Chat.launch.session_id') FROM agents WHERE id='$agent';")
[[ -n $session ]]

evidence drive click --button right 320,22 >/dev/null
evidence drive click 'to terminal' >/dev/null
evidence drive wait 'Resumed conversation' --timeout 30 >/dev/null
evidence drive click 700,400 >/dev/null
evidence drive type '/exit' >/dev/null
evidence drive key Return >/dev/null
evidence drive wait --gone 'Resumed conversation' --timeout 5 >/dev/null 2>&1 || :
sleep 3
evidence drive hover 700,600 >/dev/null
evidence shot ended-terminal

# The chat starts with the panel as it was left here.
evidence drive click 1471,72 >/dev/null
sleep 1
evidence drive hover 700,600 >/dev/null
evidence shot ended-terminal-panel-closed

evidence drive click --button right 320,22 >/dev/null
evidence shot ended-terminal-menu
evidence drive click 'Switch to' >/dev/null
evidence drive wait 'Message' --timeout 30 >/dev/null
sleep 5
evidence drive hover 700,600 >/dev/null
evidence shot ended-terminal-switched-to-chat
read_panes
if [[ $SIDE == after ]]; then
    evidence drive wait 'The conversation' --timeout 20 >/dev/null
    read_panes | grep -Fx "chat|$session" >/dev/null
    if read_panes | grep -F 'terminal|'; then
        exit 1
    fi
fi
