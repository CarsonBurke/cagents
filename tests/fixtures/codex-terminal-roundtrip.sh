# Steps for native-evidence pair at 1500x900 with --codex tool-rows.
set -Eeuo pipefail
trap 'evidence drive observe; evidence shot codex-terminal-roundtrip-failed' ERR

thread=57240000-1111-4111-8111-111111111111
prompt='Keep the rehearsal notes in this thread.'
answer='The rehearsal notes are still here.'
scenario=$(jq -cn --arg thread "$thread" --arg answer "$answer" \
    '{threadId: $thread, name: "Rehearsal notes", items: [], answer: $answer}')
evidence env sh -c '
    printf "%s\n" "$1" >"$CODEX_HOME/fixture-turn.json"
    touch "$CODEX_HOME/fixture-rollouts" "$CODEX_HOME/fixture-user-items"
' setup "$scenario"

# Also works after the Claude comparison in the same native session.
if evidence drive wait 'saved session' --timeout 1 >/dev/null 2>&1; then
    evidence drive click 1429,125 >/dev/null
    evidence drive click 1475,62 >/dev/null
fi
channel=$(evidence cli --json channel spawn --repository '{fixture}/home/project' \
    --title 'Codex round trip' | jq -er '.data.channel.id')
agent=$(evidence cli --json agent spawn --provider codex --surface chat \
    --channel "$channel" --repository '{fixture}/home/project' --wait --timeout 30 \
    "$prompt" | jq -er '.data.agent.id')

read_pane() {
    evidence env sqlite3 -readonly '{fixture}/data/cagents-development/workspace-model.sqlite3' \
        "SELECT p.kind, p.provider_session, json_extract(a.record, '\$.console.launch.arguments[1]')
         FROM panes p JOIN agents a ON a.id=p.id WHERE p.id='$agent';"
}

wait_window_card() {
    local attempt saved
    for ((attempt = 0; attempt < 15; attempt++)); do
        saved=$(evidence env sqlite3 -readonly '{fixture}/data/cagents-development/sessions.sqlite3' \
            "SELECT c.kind_tag, CASE WHEN c.kind_tag = 'terminal'
             THEN json_extract(t.recipe_json, '\$.arguments[1]')
             ELSE json_extract(c.content_json, '\$.launch.session_id') END
             FROM cards c LEFT JOIN terminal_recipes t ON t.card_id=c.card_id
             WHERE c.card_id='$agent';")
        if [[ $saved == "$1|$thread" ]]; then
            return 0
        fi
        sleep 1
    done
    return 1
}

evidence drive wait 'Codex round trip' --timeout 30 >/dev/null
evidence drive click 'Codex round trip' >/dev/null
evidence drive wait 'still here' --timeout 20 >/dev/null
[[ $(read_pane) == "chat|$thread|" ]]
evidence drive click --button right 320,22 >/dev/null
evidence drive click 'Return to' >/dev/null

if [[ $SIDE == before ]]; then
    if ! evidence drive wait 'changed elsewhere' --timeout 3 >/dev/null 2>&1; then
        evidence drive click 1347,22 >/dev/null
    fi
    evidence drive wait 'changed elsewhere' --timeout 15 >/dev/null
    [[ $(read_pane) == "chat|$thread|" ]]
    evidence drive hover 700,400 >/dev/null
    # The failed first switch leaves no terminal from which to switch back.
    evidence shot codex-return-to-terminal
    evidence shot codex-switch-to-chat
else
    evidence drive wait 'Resumed conversation' --timeout 20 >/dev/null
    evidence drive wait 'still here' --timeout 20 >/dev/null
    [[ $(read_pane) == "terminal||$thread" ]]
    wait_window_card terminal
    evidence drive hover 700,400 >/dev/null
    evidence shot codex-return-to-terminal

    evidence drive click --button right 320,22 >/dev/null
    evidence drive click 'Switch to' >/dev/null
    evidence drive wait 'Message' --timeout 20 >/dev/null
    evidence drive wait 'still here' --timeout 20 >/dev/null
    [[ $(read_pane) == "chat|$thread|$thread" ]]
    wait_window_card chat
    evidence drive hover 700,400 >/dev/null
    evidence shot codex-switch-to-chat
fi
