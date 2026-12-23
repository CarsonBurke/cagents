# Synthetic Claude agents (chat-composer-claude.sh) held in a chosen state, for
# the scenes that need some at work. Source it once the scene has checked its
# frames and turn log with require_fixture_home, with these set:
#
#   evidence   the scene's function that runs scripts/native-evidence
#   frames     the fixture's home/.claude/fixture-frames.jsonl
#   turns      the fixture's home/.claude/fixture-turns.jsonl
#
#   agent STATE WORKTREE   starts one among the worktree's panes and returns
#                          once its first turn plays that state's frames
#
# A stopped session keeps no running agent, so a scene starts them in every
# session. The states are working, finished, permission and question.

# frames_for STATE: the frames the next agent's first turn plays. They replace
# the last agent's by renaming, so a turn that has opened those keeps them.
frames_for() {
    case $1 in
        working) printf '%s\n' '{"_sleep":3600}' ;;
        finished)
            printf '%s\n' \
                '{"type":"result","uuid":"scene-result-@TURN@","subtype":"success","is_error":false,"result":"Done."}' \
                '{"_end":true}'
            ;;
        permission)
            printf '%s\n' \
                '{"type":"control_request","request_id":"permission-@TURN@","request":{"subtype":"can_use_tool","tool_name":"Bash","tool_use_id":"tool-@TURN@","input":{"command":"cargo test --workspace","description":"Run the tests"}}}' \
                '{"_sleep":3600}'
            ;;
        question)
            printf '%s\n' \
                '{"type":"control_request","request_id":"question-@TURN@","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","tool_use_id":"tool-@TURN@","input":{"questions":[{"question":"Should recency outweigh click-through?","header":"Ranking","multiSelect":false,"options":[{"label":"Recency","description":"Newest first"},{"label":"Click-through","description":"Most opened first"}]}]}}}' \
                '{"_sleep":3600}'
            ;;
        *)
            echo "scene-agents: no frames for \`$1\`" >&2
            return 2
            ;;
    esac >"$frames.next"
    mv -f -- "$frames.next" "$frames"
}

# opened: how many turns of the synthetic agents have opened their frames.
opened() {
    grep -c '"event":"frames"' "$turns" 2>/dev/null || :
}

# agent STATE WORKTREE: a synthetic Claude among the worktree's panes.
agent() {
    local state=$1 worktree=$2 before
    # The turn log must exist before the agents start.
    : >>"$turns"
    before=$(opened)
    frames_for "$state"
    evidence cli agent spawn --provider claude --model haiku --surface chat \
        --repository "${worktree%/.worktrees/*}" --worktree "$worktree" \
        --prompt "Fixture: $state" >/dev/null
    # The next state replaces the frames once this agent's first turn has
    # opened them, which its turn log records.
    for _ in $(seq 60); do
        [ "$(opened)" -gt "$before" ] && return
        sleep 0.5
    done
    echo "the $state agent in $worktree did not start its turn" >&2
    return 1
}
