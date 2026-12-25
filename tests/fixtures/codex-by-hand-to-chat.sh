# Steps for native-evidence pair at 1500x900 with --codex tool-rows: a person
# types `codex` in a shell, and switches it to chat once it has answered.
set -Eeuo pipefail
trap 'evidence drive observe; evidence shot codex-by-hand-failed' ERR

prompt='Which tests cover the date parser?'
evidence env sh -c 'mkdir -p "$XDG_CONFIG_HOME/fish"
    printf "set -g fish_greeting\nfunction fish_prompt\n printf \"project> \"\nend\n" \
        >"$XDG_CONFIG_HOME/fish/config.fish"'
evidence cli --json channel spawn --repository '{fixture}/home/project' \
    --title 'Date parser' >/dev/null
evidence drive wait 'Open channel Date parser' --timeout 30 >/dev/null
evidence drive click 'Open channel Date parser' >/dev/null
sleep 2
evidence drive key ctrl+shift+t >/dev/null
sleep 4
evidence drive type "codex '$prompt'" >/dev/null
evidence drive key Return >/dev/null
evidence drive wait 'Fixture reply' --timeout 20 >/dev/null
# The daemon looks for the conversation the terminal is in every few seconds.
sleep 6
evidence drive hover 700,600 >/dev/null
evidence shot codex-by-hand

evidence drive click --button right 320,22 >/dev/null
sleep 1
evidence shot codex-by-hand-menu
evidence drive click 'Switch to' >/dev/null || [[ $SIDE == before ]]
if [[ $SIDE == after ]]; then
    evidence drive wait 'Message' --timeout 30 >/dev/null
    evidence drive wait 'Fixture reply' --timeout 20 >/dev/null
    # The chat took the terminal's place, on its conversation.
    [[ $(evidence env sqlite3 -readonly \
        '{fixture}/data/cagents-development/workspace-model.sqlite3' \
        'SELECT kind FROM panes ORDER BY 1;') == chat ]]
fi
sleep 3
evidence drive hover 700,600 >/dev/null
evidence shot codex-by-hand-switched
