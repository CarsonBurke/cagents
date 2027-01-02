#!/usr/bin/env bash
# Offline native-chat fixture. The first turn stays busy until interrupted,
# allowing the UI to exercise both asynchronous delivery priorities. Later
# turns complete immediately so the same session also covers the idle composer.
# While fixture-first-turn-seconds holds a whole number of seconds, the first
# turn instead finishes by itself that long after it starts, as real work
# does, unless it is interrupted first. While fixture-turn-seconds holds one,
# every turn does so. While fixture-hold-turn exists, such a turn whose time is
# up goes on until the file is removed.
set -eu
. "$(dirname -- "$(readlink -f -- "$0")")/lib/fixture-home.sh"
require_fixture_home CLAUDE_CONFIG_DIR

if [ "${1:-}" = --version ]; then
    printf '%s\n' '2.1.286 (Claude Code fixture)'
    exit 0
fi
config=$fixture_home_resolved
# While this file has a line, the account's sign-in is refused, in that line's
# words: every prompt, usage request and account check says so, until
# `auth login` signs in again.
refused_login=$config/fixture-login-refused
# A terminal's launch carries cagents' message hooks ahead of its own
# arguments, and Claude Code takes such an option before a subcommand.
if [ "${2:-}" = auth ]; then
    case $1 in
        --plugin-dir=*) shift ;;
    esac
fi
if [ "${1:-}" = auth ] && [ "${2:-}" = login ]; then
    printf '%s\n' 'Opening the browser to sign in…'
    sleep "$(cat "$config/fixture-login-seconds" 2>/dev/null || echo 2)"
    # While this file is there, signing in fails and changes nothing.
    if [ -e "$config/fixture-login-fails" ]; then
        printf '%s\n' 'Login failed: the sign-in was not completed.' >&2
        exit 1
    fi
    rm -f "$refused_login"
    # A sign-in signs in whoever this names, where a scene shows one.
    if [ -f "$config/fixture-auth-after-login.json" ]; then
        mv -- "$config/fixture-auth-after-login.json" "$config/fixture-auth-status.json"
    fi
    printf '%s\n' 'Login successful.'
    exit 0
fi
if [ "${1:-}" = auth ]; then
    if [ -f "$config/fixture-auth-status.json" ]; then
        cat "$config/fixture-auth-status.json"
    else
        printf '%s\n' '{"loggedIn":true,"email":"fixture@example.test","subscriptionType":"pro"}'
    fi
    exit 0
fi

# A terminal pane runs Claude Code's interactive CLI rather than stream-json.
# Hand a launch on a terminal that asks for no headless mode to the offline
# terminal Claude, under node as an npm installation runs, so cagents
# recognizes and observes it as Claude. See docs/chat-composer-fixture.md.
terminal_claude=${0%/*}/../libexec/claude-terminal/claude
if [ "${1:-}" = agents ] && [ "${2:-}" = --json ] && [ -f "$terminal_claude" ]; then
    exec node "$terminal_claude" "$@"
fi
if [ -t 0 ] && [ -t 1 ] && [ -f "$terminal_claude" ]; then
    headless=false
    for argument in "$@"; do
        case $argument in
            -p | --print | --input-format* | --output-format*) headless=true ;;
        esac
    done
    if [ "$headless" = false ]; then
        terminal_claude=$(cd -- "${terminal_claude%/*}" && pwd -P)/claude
        exec node "$terminal_claude" "$@"
    fi
fi

# Everything above runs under any POSIX shell, as the version, sign-in and
# terminal checks do. The session reads EPOCHREALTIME and mapfile and waits
# with fractional read timeouts, so it needs bash 5. macOS's /bin/bash is
# 3.2: put a newer bash, such as Homebrew's, ahead of it on PATH.
if [ "${BASH_VERSINFO:-0}" -lt 5 ]; then
    for bash5 in /opt/homebrew/bin/bash /usr/local/bin/bash; do
        if [ -x "$bash5" ] && "$bash5" -c '[ "${BASH_VERSINFO:-0}" -ge 5 ]' 2>/dev/null; then
            exec "$bash5" "$0" ${1+"$@"}
        fi
    done
    printf '%s needs bash 5 or later, not %s. Put a newer bash ahead of it on PATH.\n' \
        "$0" "${BASH_VERSION:-a shell that is not bash}" >&2
    exit 1
fi

session=aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa
resumed=
launch_model=
# The MCP servers the launch names, as JSON; see cagents_tool_results.
mcp_config=
# The mode the session reports, as Claude Code reports the one it launched in.
launch_mode=default
# Whether the launch lets the session go over to bypassPermissions, as only
# one launched in that mode does.
allows_bypass=false
# The app's account check starts the provider without keeping a session. It
# is not a conversation, so the launch and stop switches leave it alone.
probe=false
while [ "$#" -gt 0 ]; do
    case "$1" in
        --no-session-persistence) probe=true ;;
        --session-id) shift; session=$1 ;;
        --session-id=*) session=${1#*=} ;;
        --resume) shift; session=$1; resumed=$1 ;;
        --resume=*) session=${1#*=}; resumed=$session ;;
        --model) shift; launch_model=$1 ;;
        --model=*) launch_model=${1#*=} ;;
        --permission-mode) shift; launch_mode=$1 ;;
        --permission-mode=*) launch_mode=${1#*=} ;;
        --dangerously-skip-permissions) launch_mode=bypassPermissions ;;
        --mcp-config) shift; mcp_config=$1 ;;
        --mcp-config=*) mcp_config=${1#*=} ;;
    esac
    shift
done
# The mode the session is in: the launch's, then each one set or approved.
current_mode=$launch_mode
[ "$launch_mode" != bypassPermissions ] || allows_bypass=true
# The cagents scheduling server the launch names, which answers its tools.
cagents_server=$(jq -r '.mcpServers.cagents.command // empty' <<< "${mcp_config:-null}" 2>/dev/null)
mapfile -t cagents_server_arguments < <(jq -r '.mcpServers.cagents.args[]?' <<< "${mcp_config:-null}" 2>/dev/null)

# Native chat restores from the provider's exact on-disk transcript after a
# daemon restart. Mirror that contract rather than emitting an ephemeral stream.
umask 077
task_scene=
task_scene_file=$config/fixture-agent-task-receipt.json
if [ -e "$task_scene_file" ] || [ -L "$task_scene_file" ]; then
    if [ ! -f "$task_scene_file" ] || [ -L "$task_scene_file" ] ||
        ! task_scene=$(jq -ers 'select(length == 1) | .[0]
            | select(type == "object" and keys == ["situation", "status"])
            | select(.situation == "text" or .situation == "task-only")
            | select(.status == "completed" or .status == "failed")
            | .situation + "-" + .status' "$task_scene_file" 2>/dev/null); then
        printf '%s\n' 'Invalid fixture-agent-task-receipt.json' >&2
        exit 2
    fi
fi
cwd=$(pwd -P)
project=$(printf '%s\n' "$cwd" | jq -Rr 'gsub("[^a-zA-Z0-9]"; "-")')
history=$config/projects/$project/$session.jsonl
require_fixture_home CLAUDE_CONFIG_DIR "$history"
require_fixture_home CLAUDE_CONFIG_DIR "$config/fixture-launches"
require_fixture_home CLAUDE_CONFIG_DIR "$config/fixture-frames.exited"
# Optional launch record: while fixture-launches exists, each provider start
# appends the conversation it resumed, or `new`, so a check can tell a
# resume of the same conversation from a second start.
if [ "$probe" = false ] && [ -f "$config/fixture-launches" ]; then
    printf '%s\n' "${resumed:-new}" >> "$config/fixture-launches"
fi
# Optional resume failure: while fixture-fail-resume exists, the next resumed
# start exits before it answers, as a provider that cannot start would. The
# file is removed first, so the start after it resumes normally.
if [ "$probe" = false ] && [ -n "$resumed" ] && [ -e "$config/fixture-fail-resume" ]; then
    rm -f "$config/fixture-fail-resume"
    printf '%s\n' 'fixture: the resumed provider could not start' >&2
    exit 1
fi
mkdir -p "$(dirname "$history")"
parent=null
turn=0
if [ -f "$history" ]; then
    # As Claude Code does, skip a line that isn't a record, such as one a
    # crash cut short, rather than refusing the whole transcript. Read as a
    # stream, since a long transcript is over a hundred megabytes.
    #
    # The next record follows the last one of the conversation; a title or a
    # queue entry, which has no UUID, is none. Count the prompts handled, not
    # assistant records: a failed turn writes none and a delivered one writes
    # two.
    { read -r parent && read -r turn; } < <(jq -nrR '
        reduce (inputs | fromjson? | objects) as $record ({parent: null, turn: 0};
            .parent = ($record.uuid // .parent)
            | if $record | .type == "user" and (.origin.kind // "") != "task-notification"
                and (.isMeta // .isCompactSummary // .repeatsCompactSummary // false) != true
                and ((.message.content | type) == "string" or ((.message.content | type) == "array"
                    and any(.message.content[]; .type != "tool_result")))
              then .turn += 1 else . end)
        | .parent, .turn' "$history") || {
        printf '%s\n' 'fixture: could not read the saved conversation' >&2
        exit 2
    }
    # A line cut short has no newline, and the next record must not join it.
    # Counted in bytes: a crash can leave NULs, which a shell string drops.
    # A fixture with a separate writer can leave the line for it to finish.
    if [ ! -f "$config/fixture-active-transcript-writer" ] && [ -s "$history" ] &&
        [ "$(tail -c 1 -- "$history" | wc -l)" -eq 0 ]; then
        printf '\n' >>"$history"
    fi
fi
# Resume from an earlier main record to reproduce a provider branch without
# removing anything the person previously saw. Keep the full turn counter so
# later generated record IDs remain distinct on every branch.
if [ "$probe" = false ] && [ -n "$resumed" ] && [ -f "$config/fixture-resume-parent" ]; then
    resume_parent=$(cat "$config/fixture-resume-parent")
    if ! jq -enR --arg uuid "$resume_parent" \
        'any(inputs | fromjson? | objects; .uuid == $uuid and (.isSidechain // false) != true and (.teamName // "") == "")' \
        "$history" >/dev/null; then
        printf '%s\n' 'Invalid fixture-resume-parent: expected an existing main record UUID' >&2
        exit 2
    fi
    parent=$resume_parent
fi
# Claude dates every line of a transcript, and cagents counts no work it can't
# date. The wire carries no such field.
written_at='(now | {timestamp: (strftime("%Y-%m-%dT%H:%M:%S.") + (. * 1000 | floor % 1000 + 1000 | tostring | .[1:]) + "Z")})'
persist_record() {
    record=$(printf '%s' "$1" | jq -c --arg session "$session" --arg cwd "$cwd" --arg parent "$parent" \
        "$written_at"' + . + {sessionId:$session,cwd:$cwd,parentUuid:(if $parent == "null" then null else $parent end)}')
    printf '%s\n' "$record" >> "$history"
    parent=$(printf '%s' "$record" | jq -r '.uuid')
}

# Optional tool-heavy transcript for compact activity/disclosure acceptance.
# Every final frame is recorded through the same history path as live frames.
emit_record() {
    persist_record "$1"
    printf '%s\n' "$1"
}

# `/compact` replaces the context with a summary as Claude Code does. The
# boundary starts a new parent chain, linked back to the turns it summarised
# only by logicalParentUuid; the wire folds the summary's transcript flags
# into isSynthetic. After the summary, the prompt is recorded as a command
# run in the terminal, which is the record that counts the turn on resume.
compact_turn() {
    boundary=fixture-compact-$turn
    jq -cn --arg uuid "$boundary" --arg session "$session" \
        '{type:"system",subtype:"compact_boundary",uuid:$uuid,session_id:$session,compact_metadata:{trigger:"manual",pre_tokens:48000}}'
    jq -cn --arg uuid "$boundary" --arg session "$session" --arg cwd "$cwd" --arg previous "$parent" \
        '{type:"system",subtype:"compact_boundary",uuid:$uuid,parentUuid:null,logicalParentUuid:(if $previous == "null" then null else $previous end),sessionId:$session,cwd:$cwd,content:"Conversation compacted",compactMetadata:{trigger:"manual",preTokens:48000}}' >> "$history"
    parent=$boundary
    summary="This session is being continued from a previous conversation that ran out of context. The summary below covers the earlier portion of the conversation.

Summary:
1. The submission logs were compared with the last successful run.
2. The failure is in the scoring step; nothing has been changed yet."
    persist_record "$(jq -cn --arg turn "$turn" --arg text "$summary" '{type:"user",uuid:("fixture-compact-summary-"+$turn),isCompactSummary:true,isVisibleInTranscriptOnly:true,message:{role:"user",content:$text}}')"
    jq -cn --arg turn "$turn" --arg text "$summary" \
        '{type:"user",uuid:("fixture-compact-summary-"+$turn),isSynthetic:true,message:{role:"user",content:$text}}'
    # After the summary the transcript records the command as one run
    # directly in the terminal, with its output.
    persist_record "$(jq -cn --arg turn "$turn" '{type:"user",uuid:("fixture-compact-caveat-"+$turn),isMeta:true,message:{role:"user",content:"<local-command-caveat>Caveat: The messages below were generated by the user while running local commands. DO NOT respond to these messages or otherwise consider them in your response unless the user explicitly asks you to.</local-command-caveat>"}}')"
    persist_record "$(jq -cn --arg turn "$turn" '{type:"user",uuid:("fixture-compact-command-"+$turn),message:{role:"user",content:"<command-name>/compact</command-name>\n            <command-message>compact</command-message>\n            <command-args></command-args>"}}')"
    persist_record "$(jq -cn --arg turn "$turn" '{type:"user",uuid:("fixture-compact-output-"+$turn),repeatsCompactSummary:true,message:{role:"user",content:"<local-command-stdout>Compacted </local-command-stdout>"}}')"
    jq -cn --arg session "$session" --arg turn "$turn" \
        '{type:"result",uuid:("fixture-result-"+$turn),subtype:"success",is_error:false,session_id:$session}'
}

# Optional automatic compaction: while fixture-compaction exists, the turn
# that starts the queued messages after a Send now first compacts the
# conversation by itself, as Claude Code 2.1.325 does when the context is
# over its limit. It reports the `compacting` status, holds until
# fixture-release.compacted exists in the config directory (or for five
# minutes), still reading controls and queued input, then writes the
# boundary and summary and reports the status cleared with the file's first
# line as `compact_result`: `success` (the default) or `failed`. A Send now
# meanwhile is answered `delivering`, as Claude Code answers one over a
# turn compacting by itself, and everything queued then starts together. A
# Stop ends the turn there; its queued messages go with it.
compacting=0
compaction_result=success
if [ -s "$config/fixture-compaction" ]; then
    compaction_result=$(sed -n 1p "$config/fixture-compaction")
fi
case $compaction_result in
    success | failed) ;;
    *)
        printf '%s\n' "fixture: fixture-compaction must say success or failed, not '$compaction_result'" >&2
        exit 2
        ;;
esac
auto_compact() {
    local deadline boundary=fixture-auto-compact-$turn
    compacting=1
    busy=true
    jq -cn --arg session "$session" \
        '{type:"system",subtype:"status",status:"compacting",compact_output_chars:0,uuid:"fixture-compacting",session_id:$session}'
    deadline=$((${EPOCHREALTIME/./} + 300000000))
    while [ ! -e "$config/fixture-release.compacted" ] && [ "${EPOCHREALTIME/./}" -lt "$deadline" ]; do
        if ! wait_stream_input 250000 cancel; then
            compacting=0
            return 1
        fi
    done
    compacting=0
    if [ "$compaction_result" = success ]; then
        jq -cn --arg uuid "$boundary" --arg session "$session" \
            '{type:"system",subtype:"compact_boundary",uuid:$uuid,session_id:$session,compact_metadata:{trigger:"auto",pre_tokens:180000}}'
        jq -cn --arg uuid "$boundary" --arg session "$session" --arg cwd "$cwd" --arg previous "$parent" \
            '{type:"system",subtype:"compact_boundary",uuid:$uuid,parentUuid:null,logicalParentUuid:(if $previous == "null" then null else $previous end),sessionId:$session,cwd:$cwd,content:"Conversation compacted",compactMetadata:{trigger:"auto",preTokens:180000}}' >> "$history"
        parent=$boundary
        emit_record "$(jq -cn --arg turn "$turn" '{type:"user",uuid:("fixture-auto-compact-summary-"+$turn),isSynthetic:true,message:{role:"user",content:"This session is being continued from a previous conversation that ran out of context. The summary below covers the earlier portion of the conversation.\n\nSummary:\n1. The submission logs were compared with the last successful run.\n2. The failure is in the scoring step; nothing has been changed yet."}}')"
        jq -cn --arg session "$session" \
            '{type:"system",subtype:"status",status:null,compact_result:"success",uuid:"fixture-compacted",session_id:$session}'
    else
        jq -cn --arg session "$session" \
            '{type:"system",subtype:"status",status:null,compact_result:"failed",compact_error:"The summary request failed",uuid:"fixture-compacted",session_id:$session}'
    fi
}

# A fixed live receipt precedes its launch acknowledgement, without a timer.
# The main result ends the turn; only the receipt/ACK can settle its Agent.
task_receipt_turn() {
    agent_tool=fixture-agent-tool-$turn
    agent_task=fixture-agent-task-$turn
    agent_status=${task_scene##*-}
    emit_record "$(jq -cn --arg turn "$turn" --arg tool "$agent_tool" '{type:"assistant",uuid:("fixture-agent-launch-"+$turn),message:{id:("fixture-agent-launch-"+$turn),role:"assistant",content:[{type:"tool_use",id:$tool,name:"Agent",input:{description:"Check receipt settlement",run_in_background:true}}]}}')"
    emit_record "$(jq -cn --arg turn "$turn" --arg tool "$agent_tool" --arg task "$agent_task" '{type:"system",subtype:"task_started",uuid:("fixture-agent-start-"+$turn),task_id:$task,tool_use_id:$tool,task_type:"local_agent",description:"Check receipt settlement"}')"
    case $task_scene in
        text-*)
            emit_record "$(jq -cn --arg turn "$turn" --arg tool "$agent_tool" --arg task "$agent_task" --arg status "$agent_status" '{type:"user",uuid:("fixture-agent-notice-"+$turn),origin:{kind:"task-notification"},message:{role:"user",content:("<task-notification>\n<task-id>"+$task+"</task-id>\n<tool-use-id>"+$tool+"</tool-use-id>\n<status>"+$status+"</status>\n<summary>Offline Agent task "+$status+"</summary>\n<result>Offline report.</result>\n</task-notification>")}}')"
            ;;
        task-only-*)
            emit_record "$(jq -cn --arg turn "$turn" --arg task "$agent_task" --arg status "$agent_status" '{type:"system",subtype:"task_notification",uuid:("fixture-agent-notice-"+$turn),task_id:$task,status:$status,summary:("Offline Agent task "+$status)}')"
            ;;
    esac
    emit_record "$(jq -cn --arg turn "$turn" --arg tool "$agent_tool" --arg task "$agent_task" '{type:"user",uuid:("fixture-agent-ack-"+$turn),tool_use_result:{status:"async_launched",agentId:$task},message:{role:"user",content:[{type:"tool_result",tool_use_id:$tool,content:"Launched"}]}}')"
    emit_record "$(jq -cn --arg turn "$turn" '{type:"assistant",uuid:("fixture-agent-answer-"+$turn),message:{id:("fixture-agent-answer-"+$turn),role:"assistant",content:[{type:"text",text:"The offline task receipt has arrived."}]}}')"
    emit_record "$(jq -cn --arg session "$session" --arg turn "$turn" '{type:"result",uuid:("fixture-agent-result-"+$turn),subtype:"success",is_error:false,session_id:$session}')"
}

verbosity_turn() {
    input=$(jq -cn '{path:"src/app.rs",prompt:("Internal skill and protocol framing.\n" * 80)}')
    first=$(printf '%s' "$input" | jq -Rs '.[0:30]')
    rest=$(printf '%s' "$input" | jq -Rs '.[30:]')
    jq -cn --arg id "verbosity-inspect-$turn" '{type:"stream_event",event:{type:"message_start",message:{id:$id,role:"assistant"}}}'
    jq -cn --arg id "inspect-$turn" '{type:"stream_event",event:{type:"content_block_start",index:0,content_block:{type:"tool_use",id:$id,name:"mcp__fixture__inspect",input:{}}}}'
    for delta in "$first" "$rest"; do
        jq -cn --argjson delta "$delta" '{type:"stream_event",event:{type:"content_block_delta",index:0,delta:{type:"input_json_delta",partial_json:$delta}}}'
        # Leave each partial state observable by the native UI.
        sleep 1
    done
    jq -cn '{type:"stream_event",event:{type:"content_block_stop",index:0}}'
    emit_record "$(jq -cn --arg turn "$turn" --argjson input "$input" '{type:"assistant",uuid:("verbosity-inspect-"+$turn),message:{id:("verbosity-inspect-"+$turn),role:"assistant",content:[{type:"tool_use",id:("inspect-"+$turn),name:"mcp__fixture__inspect",input:$input}]}}')"
    emit_record "$(jq -cn --arg turn "$turn" '{type:"user",uuid:("verbosity-inspect-result-"+$turn),message:{role:"user",content:[{type:"tool_result",tool_use_id:("inspect-"+$turn),content:"Complete document\nInternal successful protocol framing"}]}}')"
    emit_record "$(jq -cn --arg turn "$turn" '{type:"assistant",uuid:("verbosity-skill-"+$turn),message:{id:("verbosity-skill-"+$turn),role:"assistant",content:[{type:"tool_use",id:("skill-"+$turn),name:"Skill",input:{skill:"writing-copy",args:("Internal skill instructions. " * 80)}}]}}')"
    emit_record "$(jq -cn --arg turn "$turn" '{type:"user",uuid:("verbosity-skill-result-"+$turn),message:{role:"user",content:[{type:"tool_result",tool_use_id:("skill-"+$turn),content:"Internal skill instructions loaded"}]}}')"
    emit_record "$(jq -cn --arg turn "$turn" '{type:"assistant",uuid:("verbosity-denied-"+$turn),message:{id:("verbosity-denied-"+$turn),role:"assistant",content:[{type:"tool_use",id:("denied-"+$turn),name:"mcp__fixture__inspect",input:{path:"private.txt",prompt:"Internal framing"}}]}}')"
    emit_record "$(jq -cn --arg turn "$turn" '{type:"user",uuid:("verbosity-denied-result-"+$turn),message:{role:"user",content:[{type:"tool_result",tool_use_id:("denied-"+$turn),is_error:true,content:"Attempted read\nPermission denied"}]}}')"
    emit_record "$(jq -cn --arg turn "$turn" '{type:"assistant",uuid:("verbosity-shell-"+$turn),message:{id:("verbosity-shell-"+$turn),role:"assistant",content:[{type:"tool_use",id:("shell-"+$turn),name:"Bash",input:{command:"cat <<EOF\nheredoc payload stays in detail\nEOF"}}]}}')"
    emit_record "$(jq -cn --arg turn "$turn" '{type:"user",uuid:("verbosity-shell-result-"+$turn),message:{role:"user",content:[{type:"tool_result",tool_use_id:("shell-"+$turn),content:"Shell fixture complete"}]}}')"
}

# Optional subagents for the inspector's Agents section: one named working agent, a waiting one, a failed
# one and two finished agents that share a type, so a check can see each
# state's mark, the working-first order and how a shared name is told apart.
subagents_turn() {
    agent() {
        emit_record "$(jq -cn --arg turn "$turn" --arg id "$1" --argjson input "$2" '{type:"assistant",uuid:("fixture-"+$id+"-"+$turn),message:{id:("fixture-"+$id+"-"+$turn),role:"assistant",content:[{type:"tool_use",id:($id+"-"+$turn),name:"Agent",input:$input}]}}')"
    }
    # A background agent runs as a task, which Stop ends by its task ID.
    started() {
        emit_record "$(jq -cn --arg turn "$turn" --arg id "$1" --arg description "$2" '{type:"system",subtype:"task_started",uuid:("fixture-"+$id+"-start-"+$turn),task_id:("fixture-task-"+$id+"-"+$turn),tool_use_id:($id+"-"+$turn),task_type:"local_agent",description:$description}')"
        background_agents="$background_agents $1-$turn"
    }
    settle() {
        emit_record "$(jq -cn --arg turn "$turn" --arg id "$1" --arg result "$2" --argjson error "$3" '{type:"user",uuid:("fixture-"+$id+"-result-"+$turn),message:{role:"user",content:[{type:"tool_result",tool_use_id:($id+"-"+$turn),is_error:$error,content:$result}]}}')"
    }
    agent explore-logs '{"subagent_type":"Explore","description":"Read the failing submission logs"}'
    settle explore-logs 'The submission timed out while scoring.' false
    agent scout '{"name":"Scout","subagent_type":"Explore","description":"Map the submission pipeline","run_in_background":true}'
    started scout 'Map the submission pipeline'
    emit_record "$(jq -cn --arg turn "$turn" '{type:"assistant",uuid:("fixture-scout-answer-"+$turn),parent_tool_use_id:("scout-"+$turn),message:{id:("fixture-scout-answer-"+$turn),role:"assistant",content:[{type:"text",text:"Reading the submission script and its scoring step."}]}}')"
    agent planner '{"name":"Planner","subagent_type":"Plan","description":"Plan a retry that fits the time limit","run_in_background":true}'
    started planner 'Plan a retry that fits the time limit'
    jq -cn --arg turn "$turn" '{type:"stream_event",parent_tool_use_id:("planner-"+$turn),event:{type:"error",error:{type:"rate_limit_error",message:"Waiting for the rate limit to reset"}}}'
    agent builder '{"name":"Builder","subagent_type":"general-purpose","description":"Rebuild the submission archive"}'
    emit_record "$(jq -cn --arg turn "$turn" '{type:"assistant",uuid:("fixture-builder-answer-"+$turn),parent_tool_use_id:("builder-"+$turn),message:{id:("fixture-builder-answer-"+$turn),role:"assistant",content:[{type:"text",text:"Packing the submission archive."}]}}')"
    settle builder 'The archive step failed: disk quota exceeded.' true
    agent explore-history '{"subagent_type":"Explore","description":"Compare with the last successful version"}'
    settle explore-history 'The last good run used a smaller model.' false
}

# Claude Code reports each background agent that a Stop ended.
background_agents=
stop_agent() {
    local remaining known
    emit_record "$(jq -cn --arg tool "$1" '{type:"system",subtype:"task_notification",uuid:("fixture-"+$tool+"-stopped"),task_id:("fixture-task-"+$tool),tool_use_id:$tool,status:"stopped",summary:"Agent stopped"}')"
    remaining=
    for known in $background_agents; do
        [ "$known" = "$1" ] || remaining="$remaining $known"
    done
    background_agents=$remaining
}

# Optional scripted tool calls: each line of fixture-tools.jsonl is
# {"name":..., "input":{...}, "result":"...", "is_error":bool}, emitted as a
# tool call and its result on every turn, so a rendering check can choose the
# exact calls and outputs it needs. A spec with "stream": SECONDS first
# streams its input as Claude does, in input_json_delta fragments that many
# seconds apart, so the native UI's partial states can be observed. A spec
# with "denied": REASON is a call Claude Code's permission check blocked: it
# reports the block as a permission_denied advisory, as auto mode's
# classifier does, naming the call but not its input, and the call fails
# with REASON in place of any "result", so the composer offers to
# resolve blocked permissions. A spec with "out_of_memory": true runs, after
# its call, a real command that the system stops for exceeding memory, as a
# build or test can: it waits to be moved to a command cgroup of its own,
# limits that cgroup to 32 MiB and allocates past it, so the kernel ends it
# and cagents reports the stop while the turn goes on. Outside a cagents
# process scope it ends at once and nothing is reported; should it not be
# moved within 10 seconds, it ends then.
tools_file=$config/fixture-tools.jsonl
out_of_memory_command() {
    python3 -I -c '
import os, sys, time
deadline = time.monotonic() + 10
while True:
    leaf = open("/proc/self/cgroup").read().strip().rpartition("::")[2]
    name = os.path.basename(leaf)
    if name.startswith("command-"):
        break
    # Only a provider leaf has its commands moved out of it.
    if name != "provider" or time.monotonic() > deadline:
        sys.exit(0)
    time.sleep(0.05)
for name, value in (("memory.swap.max", "0"), ("memory.max", "32M")):
    try:
        with open(os.path.join("/sys/fs/cgroup" + leaf, name), "w") as limit:
            limit.write(value)
    except OSError:
        pass
held = b"x" * (64 << 20)  # written, so charged to the cgroup
' >/dev/null 2>&1 || true
}
tools_turn() {
    local specs
    # Whole, as frames_turn takes its frames.
    mapfile -t specs < "$tools_file"
    call=0
    for spec in "${specs[@]}"; do
        [ -n "$spec" ] || continue
        call=$((call + 1))
        id="tool-$turn-$call"
        delay=$(printf '%s' "$spec" | jq -r '.stream // empty')
        if [ -n "$delay" ]; then
            jq -cn --arg id "fixture-$id" '{type:"stream_event",event:{type:"message_start",message:{id:$id,role:"assistant"}}}'
            printf '%s' "$spec" | jq -c --arg id "$id" '{type:"stream_event",event:{type:"content_block_start",index:0,content_block:{type:"tool_use",id:$id,name:.name,input:{}}}}'
            printf '%s' "$spec" | jq -c '.input | tojson | [range(0; length; 12) as $at | .[$at:$at + 12]] | .[]' |
                while IFS= read -r delta; do
                    jq -cn --argjson delta "$delta" '{type:"stream_event",event:{type:"content_block_delta",index:0,delta:{type:"input_json_delta",partial_json:$delta}}}'
                    sleep "$delay"
                done
            jq -cn '{type:"stream_event",event:{type:"content_block_stop",index:0}}'
            jq -cn '{type:"stream_event",event:{type:"message_stop"}}'
        fi
        emit_record "$(printf '%s' "$spec" | jq -c --arg id "$id" '{type:"assistant",uuid:("fixture-"+$id),message:{id:("fixture-"+$id),role:"assistant",content:[{type:"tool_use",id:$id,name:.name,input:.input}]}}')"
        if [ "$(printf '%s' "$spec" | jq -r '.out_of_memory // false')" = true ]; then
            out_of_memory_command
        fi
        printf '%s' "$spec" | jq -c --arg id "$id" --arg session "$session" \
            'select(.denied | type == "string") | {type:"system",subtype:"permission_denied",uuid:("fixture-"+$id+"-denied"),tool_use_id:$id,tool_name:.name,decision_reason_type:"classifier",decision_reason:.denied,message:.denied,session_id:$session}'
        emit_record "$(printf '%s' "$spec" | jq -c --arg id "$id" '(.denied | type == "string") as $denied | {type:"user",uuid:("fixture-"+$id+"-result"),message:{role:"user",content:[{type:"tool_result",tool_use_id:$id,is_error:(if $denied then true else .is_error // false end),content:(if $denied then .denied else .result // "" end)}]}}')"
    done </dev/null
}

# One jq process writes the whole replay: a process per record would take
# minutes for a hundred conversations.
long_history_turn() {
    local records
    records=$(jq -cn --arg turn "$turn" --arg session "$session" --arg cwd "$cwd" --arg parent "$parent" \
        --argjson count "${long_history% *}" --argjson bytes "${long_history#* }" '
        ("Reviewed the failing step, its logs and the last good run. " as $phrase
         | [range(0; $bytes / ($phrase | length) | ceil)] | map($phrase) | add // "" | .[:$bytes]) as $text
        | reduce range(0; $count) as $at ({parent: (if $parent == "null" then null else $parent end), records: []};
            ("fixture-history-" + $turn + "-" + ($at | tostring)) as $uuid
            | .records += [(if $at % 2 == 0
                then {type: "user", message: {role: "user", content: ("Step \($at): " + $text)}}
                else {type: "assistant", message: {id: $uuid, role: "assistant", content: [{type: "text", text: ("Step \($at): " + $text)}]}}
                end) + {uuid: $uuid, sessionId: $session, cwd: $cwd, parentUuid: .parent}]
            | .parent = $uuid)
        | .records[]')
    [ -n "$records" ] || return 0
    printf '%s\n' "$records" >> "$history"
    printf '%s\n' "$records"
    parent=$(printf '%s\n' "$records" | tail -n 1 | jq -r '.uuid')
}

# Optional plan: while fixture-plan.md exists, each turn proposes it as
# Claude Code 2.1.325 does. Outside plan mode the turn first calls
# EnterPlanMode, which Claude Code allows without asking and reports as a
# switch to plan mode. The plan is written to the config directory's plans/
# with Write, then ExitPlanMode is called with no input of its own: Claude
# Code reads the plan file into the permission request, which only a person
# may answer, and the turn waits for that answer. Approving it switches to
# the mode the answer names and starts on the plan. Keeping it planning
# revises the plan in the same turn, with what was asked for, and proposes it
# again; the turn's result lists each plan kept in planning as a denial.
plan_file=$config/fixture-plan.md
plan_path=
plan_round=0
plan_denials='[]'
plan_turn() {
    local tool=fixture-plan-enter-$turn
    plan_round=0
    plan_denials='[]'
    busy=true
    if [ "$current_mode" != plan ]; then
        emit_record "$(jq -cn --arg turn "$turn" --arg tool "$tool" '{type:"assistant",uuid:("fixture-plan-enter-"+$turn),message:{id:("fixture-plan-enter-"+$turn),role:"assistant",content:[{type:"tool_use",id:$tool,name:"EnterPlanMode",input:{}}]}}')"
        current_mode=plan
        jq -cn --arg session "$session" '{type:"system",subtype:"status",status:null,permissionMode:"plan",session_id:$session}'
        emit_record "$(jq -cn --arg turn "$turn" --arg tool "$tool" '{type:"user",uuid:("fixture-plan-entered-"+$turn),tool_use_result:{message:"Entered plan mode. You should now focus on exploring the codebase and designing an implementation approach."},message:{role:"user",content:[{type:"tool_result",tool_use_id:$tool,content:"Entered plan mode. You should now focus on exploring the codebase and designing an implementation approach.\n\nIn plan mode, you should:\n1. Thoroughly explore the codebase to understand existing patterns\n2. Identify similar features and architectural approaches\n3. Consider multiple approaches and their trade-offs\n4. Use AskUserQuestion if you need to clarify the approach\n5. Design a concrete implementation strategy\n6. When ready, use ExitPlanMode to present your plan for approval\n\nRemember: DO NOT write or edit any files yet. This is a read-only exploration and planning phase."}]}}')"
    fi
    mkdir -p "$config/plans"
    # Named after its heading.
    plan_path=$config/plans/$(jq -Rrn '[inputs | select(startswith("# "))][0] // "plan" | ascii_downcase | gsub("[^a-z0-9]+"; "-") | gsub("^-|-$"; "")' "$plan_file").md
    cp "$plan_file" "$plan_path"
    emit_record "$(jq -cn --arg turn "$turn" '{type:"assistant",uuid:("fixture-plan-intro-"+$turn),message:{id:("fixture-plan-intro-"+$turn),role:"assistant",content:[{type:"text",text:"I have looked through the code and have a plan."}]}}')"
    tool=fixture-plan-write-$turn
    emit_record "$(jq -cn --arg turn "$turn" --arg tool "$tool" --arg path "$plan_path" --rawfile plan "$plan_path" '{type:"assistant",uuid:("fixture-plan-write-"+$turn),message:{id:("fixture-plan-write-"+$turn),role:"assistant",content:[{type:"tool_use",id:$tool,name:"Write",input:{file_path:$path,content:$plan}}]}}')"
    emit_record "$(jq -cn --arg turn "$turn" --arg tool "$tool" --arg path "$plan_path" --rawfile plan "$plan_path" '{type:"user",uuid:("fixture-plan-written-"+$turn),tool_use_result:{type:"create",filePath:$path,content:$plan,structuredPatch:[],originalFile:null,userModified:false},message:{role:"user",content:[{type:"tool_result",tool_use_id:$tool,content:("File created successfully at: "+$path+" (file state is current in your context — no need to Read it back)")}]}}')"
    plan_propose
}

# Calls ExitPlanMode on the plan as it stands and asks for the answer.
plan_propose() {
    local id tool
    plan_round=$((plan_round + 1))
    id=$turn-$plan_round
    tool=fixture-plan-tool-$id
    open_tools=$tool
    emit_record "$(jq -cn --arg id "$id" --arg tool "$tool" '{type:"assistant",uuid:("fixture-plan-call-"+$id),message:{id:("fixture-plan-call-"+$id),role:"assistant",content:[{type:"tool_use",id:$tool,name:"ExitPlanMode",input:{}}]}}')"
    jq -cn --arg id "$id" --arg tool "$tool" --arg path "$plan_path" --rawfile plan "$plan_path" \
        '{type:"control_request",request_id:("fixture-plan-"+$id),request:{subtype:"can_use_tool",tool_name:"ExitPlanMode",display_name:"ExitPlanMode",tool_use_id:$tool,requires_user_interaction:true,input:{plan:$plan,planFilePath:$path}}}'
}

# The answer to the plan plan_propose proposed. Approving it ends the turn;
# keeping it planning revises the plan and proposes it again.
plan_answered() {
    local id=${1#fixture-plan-} answer=$2 tool mode message revised
    tool=fixture-plan-tool-$id
    open_tools=
    if [ "$(printf '%s' "$answer" | jq -r '.behavior')" = allow ]; then
        mode=$(printf '%s' "$answer" | jq -r '.updatedPermissions[0].mode // "default"')
        current_mode=$mode
        jq -cn --arg session "$session" --arg mode "$mode" '{type:"system",subtype:"status",status:null,permissionMode:$mode,session_id:$session}'
        emit_record "$(jq -cn --arg id "$id" --arg tool "$tool" --arg path "$plan_path" --rawfile plan "$plan_path" '{type:"user",uuid:("fixture-plan-result-"+$id),tool_use_result:{plan:$plan,isAgent:false,filePath:$path},message:{role:"user",content:[{type:"tool_result",tool_use_id:$tool,content:("User has approved your plan. You can now start coding. Start with updating your todo list if applicable\n\nYour plan has been saved to: "+$path+"\nYou can refer back to it if needed during implementation.\n\n## Approved Plan:\n"+$plan)}]}}')"
        emit_record "$(jq -cn --arg id "$id" '{type:"assistant",uuid:("fixture-plan-reply-"+$id),message:{id:("fixture-plan-reply-"+$id),role:"assistant",content:[{type:"text",text:"Plan approved. Starting with the first step."}],usage:{input_tokens:4200,cache_read_input_tokens:53800,output_tokens:60}}}')"
        end_turn
        jq -cn --arg session "$session" --arg turn "$turn" --argjson denials "$plan_denials" \
            '{type:"result",uuid:("fixture-result-"+$turn),subtype:"success",is_error:false,permission_denials:$denials,session_id:$session}'
        session_idle
        if [ "${#queued_frames[@]}" -gt 0 ]; then deliver_queued; fi
        return 0
    fi
    message=$(printf '%s' "$answer" | jq -r '.message')
    emit_record "$(jq -cn --arg id "$id" --arg tool "$tool" --arg message "$message" '{type:"user",uuid:("fixture-plan-result-"+$id),tool_use_result:("Error: "+$message),message:{role:"user",content:[{type:"tool_result",tool_use_id:$tool,is_error:true,content:$message}]}}')"
    plan_denials=$(jq -cn --argjson denials "$plan_denials" --arg tool "$tool" --arg path "$plan_path" --rawfile plan "$plan_path" \
        '$denials + [{tool_name:"ExitPlanMode",tool_use_id:$tool,tool_input:{plan:$plan,planFilePath:$path}}]')
    # Claude rewrites the plan file with what was asked for, as a section of
    # its own, and proposes it again.
    revised=$(jq -rn --rawfile plan "$plan_path" --arg message "$message" \
        '($message | split("What they want changed:\n") | if length > 1 then .[1] else "Take smaller steps." end) as $asked
        | ($plan | rtrimstr("\n")) + "\n\n## Revised\n\n" + $asked')
    # The substitution drops the file's last newline.
    revised+=$'\n'
    tool=fixture-plan-revise-$id
    emit_record "$(jq -cn --arg id "$id" --arg tool "$tool" --arg path "$plan_path" --arg plan "$revised" '{type:"assistant",uuid:("fixture-plan-revise-"+$id),message:{id:("fixture-plan-revise-"+$id),role:"assistant",content:[{type:"tool_use",id:$tool,name:"Write",input:{file_path:$path,content:$plan}}]}}')"
    emit_record "$(jq -cn --arg id "$id" --arg tool "$tool" --arg path "$plan_path" --arg plan "$revised" --rawfile old "$plan_path" \
        '($old | rtrimstr("\n") | split("\n")) as $before | ($plan | rtrimstr("\n") | split("\n")) as $after
        | {type:"user",uuid:("fixture-plan-revised-"+$id),tool_use_result:{type:"update",filePath:$path,content:$plan,
            structuredPatch:[{oldStart:($before | length),oldLines:1,newStart:($before | length),newLines:(($after | length) - ($before | length) + 1),
                lines:([" " + $before[-1]] + ($after[($before | length):] | map("+" + .)))}],originalFile:$old,userModified:false},
          message:{role:"user",content:[{type:"tool_result",tool_use_id:$tool,content:("The file "+$path+" has been updated successfully. (file state is current in your context — no need to Read it back)")}]}}')"
    printf '%s' "$revised" > "$plan_path"
    plan_propose
}

# Optional raw stream: each line of fixture-frames.jsonl is one stream-json
# frame, emitted in order on every turn before its answer. "@TURN@" and
# "@COMMAND@" stand for the turn number and submitted command UUID.
# With fixture-frames-before-start present, the replay supplies all output for
# the prompt, including any echo, lifecycle receipt or result. Assistant and user
# frames are also recorded in the synthetic history, as Claude records them;
# system frames, such as a background task's lifecycle, are live only. A frame
# with "_history": true is only recorded, as Claude records a queued
# notification; with "_linked": true as well, it joins the conversation's
# parent chain where it stands, as Claude records what it adds to the
# model's context and streams differently, such as a skill's instructions.
# A frame with "_live": true is only emitted, as a subagent's
# frames are, which Claude records in the subagent's own transcript. A line
# {"_sleep": SECONDS} pauses while still servicing controls; interruption or
# input EOF discards the remaining replay. A line {"_await": NAME} pauses the
# same way until the file fixture-release.NAME exists in the config directory,
# so a scene can shoot one state before letting the turn go on to the next;
# after five minutes the replay goes on regardless. A line
# {"_answered": true} waits the same way, for as long as it takes, for the
# answer to a request the frames sent before it. A line
# {"_end": true} ends the turn there: the frames supply its closing result,
# such as a failed one, and the fixture adds no answer of its own. An
# assistant frame with "_streamed": true has its text sent first in the deltas
# Claude Code sends, at fixture-stream-reply's rate, and is recorded once
# whole; an interruption in between discards it. A line
# {"_exit": STATUS} ends the provider there, as a crash does, mid-turn and
# without a result; with "_once": true each such line does so only once,
# which fixture-frames.exited records by line number, so the resumed
# provider goes on. Input sent with priority "next" while a pause runs joins
# the turn at its next line, as Claude Code takes it at the turn's next step;
# "later" input waits for the turn's end.
frames_file=$config/fixture-frames.jsonl
# The last background_tasks_changed the frames sent, which a Stop for one of
# its tasks sends again without that task.
running_tasks=
frames_ended=0
# Keep IDs as JSON strings so all characters survive shell handling.
open_controls=()
track_open_control() {
    local request_id id
    request_id=$(jq -c '.request_id | strings | select(length > 0)' <<< "$1")
    [ -n "$request_id" ] || return 0
    for id in "${open_controls[@]}"; do
        [ "$id" != "$request_id" ] || return 0
    done
    open_controls+=("$request_id")
}
# Claude Code 2.1.296 withdraws each permission or question request still
# waiting when it is interrupted, before it answers the interrupt.
cancel_open_controls() {
    local id
    for id in "${open_controls[@]}"; do
        jq -cn --argjson id "$id" '{type:"control_cancel_request",request_id:$id}'
    done
    open_controls=()
}
# An answer or a replayed withdrawal settles a request the frames sent.
settle_control() {
    local id kept=()
    for id in "${open_controls[@]}"; do
        [ "$id" = "$1" ] || kept+=("$id")
    done
    open_controls=("${kept[@]}")
}

end_turn() {
    busy=false
    open_controls=()
}
# A replayed call to one of the cagents server's tools, which a launch names
# with --mcp-config when cagents keeps the conversation's schedule, is carried
# out as Claude Code does: through the server the launch names, over MCP's
# stdio transport, with its text result streamed and recorded after the call.
# So a scene's `mcp__cagents__CronCreate` schedules a job in the daemon.
cagents_tool_results() {
    local call id name input result
    [ -n "$cagents_server" ] || return 0
    while IFS= read -r call; do
        id=$(jq -r '.id' <<< "$call")
        name=$(jq -r '.name | ltrimstr("mcp__cagents__")' <<< "$call")
        input=$(jq -c '.input // {}' <<< "$call")
        result=$({
            jq -cn '{jsonrpc:"2.0",id:0,method:"initialize",params:{protocolVersion:"2025-06-18",capabilities:{},clientInfo:{name:"fixture",version:"0"}}}'
            jq -cn '{jsonrpc:"2.0",method:"notifications/initialized"}'
            jq -cn --arg name "$name" --argjson input "$input" \
                '{jsonrpc:"2.0",id:1,method:"tools/call",params:{name:$name,arguments:$input}}'
        } | "$cagents_server" "${cagents_server_arguments[@]}" | jq -c 'select(.id == 1) | .result // {content:[{type:"text",text:.error.message}],isError:true}')
        [ -n "$result" ] || result='{"content":[{"type":"text","text":"The cagents MCP server did not answer."}],"isError":true}'
        emit_record "$(jq -cn --arg id "$id" --arg turn "$turn" --argjson result "$result" \
            '{type:"user",uuid:("fixture-cagents-"+$id+"-"+$turn),message:{role:"user",content:[{type:"tool_result",tool_use_id:$id,is_error:($result.isError // false),content:$result.content}]},tool_use_result:$result.content}')"
    done < <(jq -c '.message.content[]? | select(.type == "tool_use" and (.name | startswith("mcp__cagents__")))' <<< "$1")
}
# The turn takes all its frames as it begins, which the turn log's "frames"
# line marks, so a scene may then rewrite the file for the next conversation
# without cutting this one short.
frames_turn() {
    local command_uuid=$1 kind specs frames_file=${2:-$frames_file}
    mapfile -t specs < "$frames_file"
    log_turn frames
    open_tools=
    frames_ended=0
    frame_line=0
    busy=true
    for spec in "${specs[@]}"; do
        frame_line=$((frame_line + 1))
        take_steers
        [ -n "$spec" ] || continue
        delay=$(printf '%s' "$spec" | jq -r '._sleep // empty')
        if [ -n "$delay" ]; then
            if ! [[ $delay =~ ^([0-9]+([.][0-9]*)?|[.][0-9]+)$ ]]; then
                printf '%s\n' "fixture: line $frame_line of $frames_file: _sleep must hold nonnegative seconds, not $delay" >&2
                exit 2
            fi
            delay_us=$(seconds_microseconds "$delay")
            # Keep the input owner alive during a replay pause, just as while
            # streaming answer deltas. EOF cancels this optional replay.
            if ! wait_stream_input "$delay_us" cancel; then
                frames_ended=1
                return
            fi
            continue
        fi
        release=$(printf '%s' "$spec" | jq -r '._await // empty')
        if [ -n "$release" ]; then
            if ! [[ $release =~ ^[A-Za-z0-9_-]+$ ]]; then
                printf '%s\n' "fixture: line $frame_line of $frames_file: _await must name a release in letters, digits, - or _, not $release" >&2
                exit 2
            fi
            awaited_until=$((${EPOCHREALTIME/./} + 300000000))
            while [ ! -e "$config/fixture-release.$release" ]; do
                if [ "${EPOCHREALTIME/./}" -ge "$awaited_until" ]; then
                    printf '%s\n' "fixture: line $frame_line of $frames_file: fixture-release.$release did not appear; going on" >&2
                    break
                fi
                if ! wait_stream_input 250000 cancel; then
                    frames_ended=1
                    return
                fi
            done
            continue
        fi
        # Waits, however long, for the answer to a request sent before it.
        if [ "$(printf '%s' "$spec" | jq -r '._answered // false')" = true ]; then
            while [ -z "$control_answer" ]; do
                if ! wait_stream_input 250000 cancel; then
                    frames_ended=1
                    return
                fi
            done
            control_answer=
            log_turn answered
            continue
        fi
        if [ "$(printf '%s' "$spec" | jq -r '._end // false')" = true ]; then
            frames_ended=1
            end_turn
            return
        fi
        status=$(printf '%s' "$spec" | jq -r '._exit // empty')
        if [ -n "$status" ]; then
            case $status in
                [0-9] | [1-9][0-9] | 1[0-9][0-9] | 2[0-4][0-9] | 25[0-5]) ;;
                *)
                    printf '%s\n' "fixture: line $frame_line of $frames_file: _exit must be a status from 0 to 255, not $status" >&2
                    exit 2
                    ;;
            esac
            if [ "$(printf '%s' "$spec" | jq -r '._once // false')" = true ]; then
                # The lines that have exited once, by number.
                ! grep -qxF "$frame_line" "$config/fixture-frames.exited" 2>/dev/null || continue
                printf '%s\n' "$frame_line" >>"$config/fixture-frames.exited"
            fi
            printf '%s\n' "fixture: the provider exited with status $status mid-turn" >&2
            exit "$status"
        fi
        frame=$(printf '%s' "$spec" | jq -c --arg turn "$turn" --arg command "$command_uuid" \
            'walk(if type == "string" then gsub("@TURN@"; $turn) | gsub("@COMMAND@"; $command) else . end)')
        if [ "$(printf '%s' "$frame" | jq -r '._history // false')" = true ]; then
            if [ "$(printf '%s' "$frame" | jq -r '._linked // false')" = true ]; then
                persist_record "$(printf '%s' "$frame" | jq -c 'del(._history, ._linked)')"
            else
                printf '%s' "$frame" | jq -c --arg session "$session" --arg cwd "$cwd" \
                    "$written_at"' + del(._history) + {sessionId:$session,cwd:$cwd}' >> "$history"
            fi
            continue
        fi
        if [ "$(printf '%s' "$frame" | jq -r '._streamed // false')" = true ]; then
            frame=$(printf '%s' "$frame" | jq -c 'del(._streamed)')
            if ! stream_text "$(jq -r '.message.id' <<< "$frame")" cancel \
                < <(printf '%s' "$frame" | jq -j '.message.content[] | select(.type == "text") | .text'); then
                frames_ended=1
                return
            fi
        fi
        kind=$(jq -r '.type' <<< "$frame")
        # A status that names another permission mode puts the session in it.
        if [ "$kind" = system ]; then
            current_mode=$(jq -r --arg mode "$current_mode" '.permissionMode // $mode' <<< "$frame")
        fi
        case $kind in
            control_request) track_open_control "$frame" ;;
            control_cancel_request) settle_control "$(jq -c '.request_id' <<< "$frame")" ;;
            result) open_controls=() ;;
            system)
                [ "$(jq -r '.subtype' <<< "$frame")" != background_tasks_changed ] || running_tasks=$frame
                ;;
        esac
        if [ "$(printf '%s' "$frame" | jq -r '._live // false')" = true ]; then
            printf '%s\n' "$frame" | jq -c 'del(._live)'
            continue
        fi
        case $kind in
            assistant|user)
                emit_record "$frame"
                [ "$kind" != assistant ] || cagents_tool_results "$frame"
                # The main conversation's calls still awaiting a result,
                # which a stop cuts short.
                if [ "$(printf '%s' "$frame" | jq -r '.parent_tool_use_id // empty')" = "" ]; then
                    # The cagents server answered its own calls above.
                    open_tools=$(printf '%s' "$frame" | jq -r --arg open "$open_tools" \
                        --arg served "$cagents_server" '
                        ($open | split(" ") | map(select(. != ""))) as $known
                        | [.message.content | if type == "array" then .[] else empty end] as $blocks
                        | ($known + [$blocks[] | select(.type == "tool_use")
                            | select(($served != "" and (.name | startswith("mcp__cagents__"))) | not) | .id])
                          - [$blocks[] | select(.type == "tool_result") | .tool_use_id]
                        | join(" ")')
                fi
                ;;
            *) printf '%s\n' "$frame" ;;
        esac
    done
    open_tools=
} </dev/null

# Optional real work: while the config directory holds an executable
# fixture-work, each turn is that program's. It runs in the conversation's
# directory with the transcript's path, the turn number and the step number as
# arguments, the prompt on its input, in FIXTURE_ANSWER the last answer the turn
# got to a permission or question request and in FIXTURE_MODE the permission mode
# the session is in, and prints frames as fixture-frames.jsonl holds them. They
# are played, and it runs again for the next step, until a frame ends the turn
# or it prints nothing. So a scene's agents can really edit, commit and push,
# and wait for something with a short `_sleep` each step, which leaves the turn
# open to a stop, an answer or the provider's end.
work_file=$config/fixture-work
control_answer=
work_turn() {
    local command_uuid=$1 prompt=$2 step=0 frames=$config/fixture-work.$$
    control_answer=
    frames_ended=0
    while [ "$frames_ended" = 0 ]; do
        step=$((step + 1))
        printf '%s' "$prompt" | FIXTURE_ANSWER=$control_answer FIXTURE_MODE=$current_mode \
            "$work_file" "$history" "$turn" "$step" 3<&- >"$frames" || {
            printf '%s\n' "fixture: $work_file failed at step $step" >&2
            rm -f -- "$frames"
            exit 2
        }
        [ -s "$frames" ] || break
        frames_turn "$command_uuid" "$frames"
    done
    rm -f -- "$frames"
}

# Optional real command: every turn runs the first line of
# fixture-run-command as a Bash call, in a child of this provider process as
# Claude's Bash tool does, and reports its output and exit code. Checks of
# where a provider's commands run, and of a command the system stops, use it.
run_file=$config/fixture-run-command
# fixture-run-once is the same for one turn: the first turn to start after it
# is written takes it, so of several providers sharing this configuration,
# only that one runs it.
once_file=$config/fixture-run-once
run_turn() {
    id="run-$turn"
    command=$(head -n 1 "$1")
    emit_record "$(jq -cn --arg id "$id" --arg command "$command" '{type:"assistant",uuid:("fixture-"+$id),message:{id:("fixture-"+$id),role:"assistant",content:[{type:"tool_use",id:$id,name:"Bash",input:{command:$command,description:"Run the fixture command"}}]}}')"
    status=0
    output=$(sh -c "$command" 2>&1 </dev/null) || status=$?
    emit_record "$(jq -cn --arg id "$id" --arg output "$output" --argjson status "$status" '{type:"user",uuid:("fixture-"+$id+"-result"),message:{role:"user",content:[{type:"tool_result",tool_use_id:$id,is_error:($status != 0),content:(if $status == 0 then $output else ($output + (if $output == "" then "" else "\n" end) + "Exit code \($status)") end)}]}}')"
}

# Optional provider-produced image for image preview/viewer acceptance: each
# turn returns this PNG as a base64 block. Native launches drop CAGENTS_*
# variables, so the provider home's fixture-image.png is the default.
fixture_image=${CAGENTS_FIXTURE_IMAGE:-$HOME/fixture-image.png}
image_turn() {
    emit_record "$(base64 -w0 "$fixture_image" | jq -Rsc --arg turn "$turn" '{type:"assistant",uuid:("fixture-image-"+$turn),message:{id:("fixture-image-"+$turn),role:"assistant",content:[{type:"text",text:"Here is the chart from the failed run."},{type:"image",source:{type:"base64",media_type:"image/png",data:.}}]}}')"
}

# Optional behaviors. The daemon removes CAGENTS_* variables from a
# provider's environment, so each is also enabled by a file in the config
# directory. The variables still work when this script is run directly.
fixture_switch() {
    [ "$1" = 1 ] || [ -e "$config/$2" ]
}
fast_fixture=0
if fixture_switch "${CAGENTS_FIXTURE_FAST_MODE:-0}" fixture-fast-mode; then fast_fixture=1; fi
verbosity=0
if fixture_switch "${CAGENTS_FIXTURE_VERBOSITY:-0}" fixture-verbosity; then verbosity=1; fi
subagents=0
if fixture_switch "${CAGENTS_FIXTURE_SUBAGENTS:-0}" fixture-subagents; then subagents=1; fi
# The switch file may hold the delay between deltas in seconds on its first
# line and the characters per delta on its second, so a provider's token rate
# can be approximated (such as 0.03 and 24 for about 800 characters a second).
stream_reply=0
stream_delay=0.25
stream_chunk=16384
if fixture_switch "${CAGENTS_FIXTURE_STREAM_REPLY:-0}" fixture-stream-reply; then
    stream_reply=1
    if [ -s "$config/fixture-stream-reply" ]; then
        stream_delay=$(sed -n 1p "$config/fixture-stream-reply")
        stream_chunk=$(sed -n 2p "$config/fixture-stream-reply")
        stream_chunk=${stream_chunk:-16384}
    fi
fi
if ! [[ $stream_delay =~ ^([0-9]+([.][0-9]*)?|[.][0-9]+)$ ]]; then
    printf '%s\n' "fixture: fixture-stream-reply must hold seconds, such as 1 or 0.25, not '$stream_delay'" >&2
    exit 2
fi
if ! [[ $stream_chunk =~ ^[1-9][0-9]*$ ]]; then
    printf '%s\n' "fixture: fixture-stream-reply's second line must be a positive number of characters, not '$stream_chunk'" >&2
    exit 2
fi
# Bash's read timeout and clock share microsecond precision.
seconds_microseconds() {
    local seconds=${1%%.*} fraction=${1#*.}
    if [[ $1 != *.* ]]; then fraction=; fi
    fraction=${fraction}000000
    fraction=${fraction:0:6}
    printf '%s\n' "$((10#${seconds:-0} * 1000000 + 10#$fraction))"
}
stream_delay_us=$(seconds_microseconds "$stream_delay")

# The Claude Code release this reports. Optional: fixture-claude-version holds
# another, such as 2.1.323, from which a Stop spares background agents.
claude_version=2.1.286
if [ -s "$config/fixture-claude-version" ]; then
    claude_version=$(head -n 1 "$config/fixture-claude-version")
fi

# Optional Send now: while fixture-send-now exists, each turn's init
# advertises interrupt_send_now_v1, as Claude Code 2.1.296 does, and an
# interrupt asking to send the queue now hands the messages queued during the
# busy turn to it rather than stopping it. The file's first line is the answer
# (delivering, the default; stopped; nothing_waiting; or lost) and its second
# the seconds to wait after answering before the turn makes way, so the state
# in between can be seen. With lost, the turn makes way as for delivering, and
# then nothing starts: the fixture goes idle without the queued messages, and
# refuses to give one back as Claude Code does one it no longer has.
send_now=0
send_now_answer=delivering
send_now_delay=0
if [ -e "$config/fixture-send-now" ]; then
    send_now=1
    if [ -s "$config/fixture-send-now" ]; then
        send_now_answer=$(sed -n 1p "$config/fixture-send-now")
        send_now_delay=$(sed -n 2p "$config/fixture-send-now")
        send_now_answer=${send_now_answer:-delivering}
        send_now_delay=${send_now_delay:-0}
    fi
    case $send_now_answer in
        delivering | stopped | nothing_waiting | lost) ;;
        *)
            printf '%s\n' "fixture: fixture-send-now must answer delivering, stopped, nothing_waiting or lost, not '$send_now_answer'" >&2
            exit 2
            ;;
    esac
    if ! [[ $send_now_delay =~ ^([0-9]+([.][0-9]*)?|[.][0-9]+)$ ]]; then
        printf '%s\n' "fixture: fixture-send-now's second line must hold seconds, such as 2 or 0.5, not '$send_now_delay'" >&2
        exit 2
    fi
fi
# The user frames queued during the busy turn, in order, one per line.
queued_frames=()
# The UUIDs a Send now answered as lost has dropped, one per line.
lost_uuids=

# Optional turn log: while fixture-turns.jsonl exists, each turn appends a line
# when it starts and one when it ends, with the time, this provider's process,
# the executables of the processes above it (the daemon that runs it among
# them), the conversation, the turn and the prompts it took. A check can then
# tell which daemon ran each prompt, and when.
turns_file=$config/fixture-turns.jsonl
require_fixture_home CLAUDE_CONFIG_DIR "$turns_file"
ancestors='[]'
if [ "$probe" = false ] && [ -f "$turns_file" ]; then
    ancestor=$PPID
    for _ in 1 2 3 4 5 6 7 8; do
        [ "$ancestor" -gt 1 ] 2>/dev/null || break
        executable=$(readlink "/proc/$ancestor/exe" 2>/dev/null) || break
        ancestors=$(jq -cn --argjson known "$ancestors" --arg executable "$executable" --argjson pid "$ancestor" \
            '$known + [{pid:$pid,executable:$executable}]')
        # The parent's PID follows the command name, which may hold spaces.
        stat=$(cat "/proc/$ancestor/stat" 2>/dev/null) || break
        stat=${stat##*) }
        read -r _ ancestor _ <<<"$stat"
    done
fi
# Turn event and the prompts it took, as a JSON array of the user frames.
log_turn() {
    [ "$probe" = false ] && [ -f "$turns_file" ] || return 0
    jq -cn --arg event "$1" --argjson frames "${2:-[]}" --arg time "${EPOCHREALTIME/,/.}" --argjson pid "$$" \
        --arg session "$session" --argjson turn "$turn" --argjson ancestors "$ancestors" \
        '{event:$event,time:($time | tonumber),pid:$pid,session:$session,turn:$turn,ancestors:$ancestors,
          prompts:[$frames[] | .message.content | if type == "array" then map(.text // "") | join("") else . end]}' \
        >> "$turns_file"
}

# Optional slow start: while fixture-slow-start exists, a conversation's
# provider waits before it reads anything, as a cold start does: the file's
# first line in seconds, or 5. The account check is not held up.
if [ "$probe" = false ] && [ -e "$config/fixture-slow-start" ]; then
    start_delay=5
    if [ -s "$config/fixture-slow-start" ]; then start_delay=$(head -n 1 "$config/fixture-slow-start"); fi
    case $start_delay in
        '' | *[!0-9.]* | *.*.* | .)
            printf '%s\n' "fixture: fixture-slow-start must hold seconds, such as 5 or 1.5, not '$start_delay'" >&2
            exit 2
            ;;
    esac
    sleep "$start_delay"
fi

busy=false
# When the busy turn finishes by itself, in microseconds of the clock.
settle_at=
first_turn_seconds=
if [ "$probe" = false ] && [ -s "$config/fixture-first-turn-seconds" ]; then
    first_turn_seconds=$(head -n 1 "$config/fixture-first-turn-seconds")
    if ! [[ $first_turn_seconds =~ ^[0-9]+$ ]]; then
        printf '%s\n' "fixture: fixture-first-turn-seconds must hold whole seconds, such as 8, not '$first_turn_seconds'" >&2
        exit 2
    fi
fi
# While fixture-turn-seconds holds a whole number of seconds, every turn, the
# first included, stays busy that long and then ends successfully, unless it
# is interrupted first: a conversation whose turns take time, so prompts
# queued behind one keep it working. deliver_queued's turn, which answers what
# the provider itself received mid-turn, still ends at once.
turn_seconds=
if [ "$probe" = false ] && [ -s "$config/fixture-turn-seconds" ]; then
    turn_seconds=$(head -n 1 "$config/fixture-turn-seconds")
    if ! [[ $turn_seconds =~ ^[0-9]+$ ]]; then
        printf '%s\n' "fixture: fixture-turn-seconds must hold whole seconds, such as 20, not '$turn_seconds'" >&2
        exit 2
    fi
fi
# While fixture-long-history holds "COUNT BYTES", the first turn of a
# conversation started then first replays COUNT earlier exchanges of about
# BYTES each, alternating prompt and answer, so a scale check gets the long
# transcripts of conversations that have run for days.
long_history=
if [ "$probe" = false ] && [ -s "$config/fixture-long-history" ]; then
    long_history=$(head -n 1 "$config/fixture-long-history")
    if ! [[ $long_history =~ ^[0-9]+\ [0-9]+$ ]]; then
        printf '%s\n' "fixture: fixture-long-history must hold a count and a size in bytes, such as 400 1536, not '$long_history'" >&2
        exit 2
    fi
fi
fast=off
model=haiku
if [ "$fast_fixture" = 1 ]; then model=opus; fi
# Optional model list: fixture-models.json holds an initialize response's
# models, such as fixtures/accounts/claude-initialize-models.json, which
# Claude Code 2.1.296 listed. It replaces the default list, a launch without
# --model starts on its `default` entry as Claude Code's does, and each turn's
# init names the full ID the chosen model resolves to.
models_file=$config/fixture-models.json
if [ -f "$models_file" ] && jq -e 'any(.models[]; .value == "default")' "$models_file" >/dev/null; then
    model=default
fi
if [ -n "$launch_model" ]; then model=$launch_model; fi
resolved_model() {
    if [ -f "$models_file" ]; then
        jq -r --arg model "$model" \
            'first(.models[] | select(.value == $model) | .resolvedModel // empty) // $model' "$models_file"
    else
        printf '%s\n' "$model"
    fi
}
# fixture-usage.json is the get_usage control response's inner response, as
# Claude Code answers the account check. Without it the account has used part
# of its five hours and of its week, both well ahead of their resets. While
# fixture-usage-refused has a line, the check is refused in that line's words
# and prompts still work, so an earlier reading grows old.
usage_file=$config/fixture-usage.json
# Keep one reader/state owner even while a reply is streaming. A timed read
# may return part of a JSON line; retain it until a newline arrives. EOF drops
# an unterminated tail, as the ordinary read loop does, but finishes the reply.
exec 3<&0
input_partial=
input_eof=false
read_frame() {
    local fragment= status=0
    if [ "$input_eof" = true ]; then return 1; fi
    if [ "$#" -eq 0 ]; then
        IFS= read -r -u 3 fragment || status=$?
    else
        IFS= read -r -u 3 -t "$1" fragment || status=$?
    fi
    input_partial+=$fragment
    if [ "$status" -eq 0 ]; then
        frame=$input_partial
        input_partial=
        return 0
    fi
    if [ "$status" -eq 1 ]; then
        input_eof=true
        input_partial=
    fi
    return 1
}

# A /btw side question, answered beside whatever turn is running and never
# written to the transcript, as Claude Code does. fixture-side-answer.md
# replaces the default answer; fixture-side-error makes Claude refuse with
# its text; fixture-side-seconds delays the answer by that many whole seconds
# without holding up other frames.
side_question() {
    local id=$1 frame=$2 delay=0 response
    if [ -s "$config/fixture-side-error" ]; then
        response=$(jq -cn --arg id "$id" --rawfile error "$config/fixture-side-error" \
            '{type:"control_response",response:{subtype:"error",request_id:$id,error:($error | sub("\\s+$"; ""))}}')
    else
        local answer=$config/fixture-side-answer.md
        [ -f "$answer" ] || answer=/dev/null
        response=$(jq -cn --arg id "$id" --rawfile text "$answer" \
            --arg question "$(printf '%s' "$frame" | jq -r '.request.question')" \
            --argjson earlier "$(printf '%s' "$frame" | jq '.request.history // [] | length')" \
            '{type:"control_response",response:{subtype:"success",request_id:$id,response:{
                response:(if $text == "" then "You asked: " + $question
                    + (if $earlier > 0 then " (after \($earlier) earlier side question" + (if $earlier > 1 then "s" else "" end) + ")" else "" end)
                    else $text end),
                synthetic:false}}}')
    fi
    if [ -s "$config/fixture-side-seconds" ]; then delay=$(tr -dc 0-9 < "$config/fixture-side-seconds"); fi
    if [ "${delay:-0}" -gt 0 ]; then
        ( sleep "$delay"; printf '%s\n' "$response" ) &
    else
        printf '%s\n' "$response"
    fi
}

handle_control() {
    local frame=$1 id subtype metadata requested uuid task tool answer= response late= queued
    id=$(printf '%s' "$frame" | jq -r '.request_id')
    subtype=$(printf '%s' "$frame" | jq -r '.request.subtype')
    metadata='{}'
    if [ "$subtype" = side_question ]; then
        side_question "$id" "$frame"
        return 0
    fi
    # Optional: while fixture-keep-queued exists, every take-back is refused
    # the way Claude Code refuses one for a message it has already picked up,
    # and the message stays queued.
    # A message a lost Send now dropped is refused the same way.
    if [ "$subtype" = cancel_async_message ] &&
        { [ -e "$config/fixture-keep-queued" ] ||
            grep -qxF -- "$(printf '%s' "$frame" | jq -r '.request.message_uuid')" <<< "$lost_uuids"; }; then
        jq -cn --arg id "$id" \
            '{type:"control_response",response:{subtype:"error",request_id:$id,error:"Message not found in queue"}}'
        return 0
    fi
    if [ "$subtype" = interrupt ] && [ "$send_now" = 1 ] &&
        [ "$(printf '%s' "$frame" | jq -r '.request.send_now // false')" = true ]; then
        subtype=send_now
        answer=$send_now_answer
        if [ "$busy" = false ] || [ "${#queued_frames[@]}" -eq 0 ]; then
            answer=nothing_waiting
        elif [ "$compacting" = 1 ]; then
            answer=delivering
        elif [ "$answer" != nothing_waiting ] && [ "${#open_controls[@]}" -gt 0 ]; then
            # Claude Code 2.1.325 stops a turn blocked on a host permission
            # or question, withdrawing its request before the Send now receipt.
            cancel_open_controls
            answer=stopped
        fi
        # Claude Code says delivering whatever becomes of them.
        metadata=$(printf '%s\n' "${queued_frames[@]}" | jq -sc --arg answer "${answer/#lost/delivering}" \
            '{still_queued: map(select(type == "object") | .uuid), send_now: $answer}')
    elif [ "$subtype" = interrupt ]; then
        cancel_open_controls
        if [ "$busy" = true ] && [ -e "$config/fixture-stop-without-reply" ]; then
            end_turn
            open_tools=
            log_turn interrupted
            jq -cn --arg session "$session" --arg turn "$turn" \
                '{type:"result",uuid:("fixture-result-"+$turn),subtype:"success",is_error:false,
                  terminal_reason:"aborted_streaming",session_id:$session}'
            session_idle
            return 0
        fi
        if [ "$busy" = false ] && [ "${#queued_frames[@]}" -gt 0 ] &&
            [ -e "$config/fixture-stop-before-queued-turn" ]; then
            # A Stop in the gap leaves the held messages queued.
            metadata=$(printf '%s\n' "${queued_frames[@]}" | jq -sc '{still_queued: map(.uuid)}')
            jq -cn --arg id "$id" --argjson metadata "$metadata" \
                '{type:"control_response",response:{subtype:"success",request_id:$id,response:$metadata}}'
            return 0
        fi
        # A plain Stop drops what this fixture holds (below), and its answer
        # says so as Claude Code's does.
        metadata='{"still_queued":[]}'
        # Optional late answer: while fixture-stop-answer-seconds holds
        # seconds, a Stop that cuts a turn short is answered only that long
        # after the turn records the stop, and the turn's result follows the
        # answer. Nothing else is read meanwhile.
        if [ "$busy" = true ] && [ -s "$config/fixture-stop-answer-seconds" ]; then
            late=$(head -n 1 "$config/fixture-stop-answer-seconds")
            if ! [[ $late =~ ^([0-9]+([.][0-9]*)?|[.][0-9]+)$ ]]; then
                printf '%s\n' "fixture: fixture-stop-answer-seconds must hold seconds, such as 4 or 2.5, not '$late'" >&2
                exit 2
            fi
        fi
    elif [ "$subtype" = initialize ]; then
        metadata=$(jq -cn --arg version "$claude_version" --arg mode "$launch_mode" '{claude_code_version:$version,current_permission_mode:$mode,models:[{value:"haiku",displayName:"Fixture Claude",supportsEffort:true,supportedEffortLevels:["low","medium","high","xhigh","max"]}]}')
        if [ "$fast_fixture" = 1 ]; then
            metadata=$(jq -cn --arg version "$claude_version" --arg fast "$fast" --arg mode "$launch_mode" '{claude_code_version:$version,current_permission_mode:$mode,model:"opus",fast_mode_state:$fast,models:[{value:"opus",displayName:"Fixture Claude",supportsEffort:true,supportedEffortLevels:["high"]}]}')
        fi
        if [ -f "$models_file" ]; then
            metadata=$(jq -cn --argjson metadata "$metadata" --slurpfile listed "$models_file" '$metadata + {models: $listed[0].models}')
        fi
        # Optional advertised commands and skills: a JSON object with
        # `commands` ([{name, description}]) and `skills` (names, or
        # {name, description}). As Claude Code does, the commands are marked
        # as its own (`builtin`, unless a command says otherwise) and each
        # skill is listed among them unmarked, which is how a skill is told
        # apart from a command.
        if [ -f "$config/fixture-commands.json" ]; then
            metadata=$(jq -cn --argjson metadata "$metadata" --slurpfile extra "$config/fixture-commands.json" '
                ($extra[0].skills // [] | map(if type == "string" then {name: ., description: ""} else . end)) as $skills
                | $metadata + $extra[0] + {
                    commands: (($extra[0].commands // [] | map({builtin: true} + .)) + $skills),
                    skills: ($skills | map(.name))
                }')
        fi
        if [ -f "$config/fixture-unconfirmed-model" ]; then
            metadata=$(printf '%s' "$metadata" | jq -c 'del(.model)')
        fi
    elif [ "$subtype" = generate_session_title ]; then
        # fixture-title holds the title this names the conversation with, and
        # records as Claude Code does. Without it there is none to give.
        metadata='{"title":null}'
        if [ -s "$config/fixture-title" ]; then
            metadata=$(jq -cn --rawfile title "$config/fixture-title" \
                '{title:($title | sub("\\s+$"; ""))}')
            if [ "$(printf '%s' "$frame" | jq -r '.request.persist // false')" = true ] &&
                [ -f "$history" ]; then
                printf '%s' "$metadata" | jq -c --arg session "$session" \
                    '{type:"ai-title",sessionId:$session,aiTitle:.title}' >>"$history"
            fi
        fi
    elif [ "$subtype" = get_settings ]; then
        # No permission rule sources or flag overlays are configured in the
        # default fixture. An empty success object is not a settings snapshot.
        # fixture-permission-settings.json, read on every request as Claude
        # reads its settings files, stands for settings edited meanwhile.
        if [ -f "$config/fixture-permission-settings.json" ]; then
            metadata=$(jq -c . "$config/fixture-permission-settings.json")
        else
            metadata='{"effective":{},"sources":[]}'
        fi
    elif [ "$subtype" = get_usage ]; then
        # fixture-usage-seconds holds the answer back that long, as a slow
        # account check does, so the app's state while it runs can be seen.
        if [ -f "$config/fixture-usage-seconds" ]; then
            usage_seconds=$(sed -n 1p "$config/fixture-usage-seconds")
            if ! [[ $usage_seconds =~ ^([0-9]+([.][0-9]*)?|[.][0-9]+)$ ]]; then
                printf '%s\n' "fixture: fixture-usage-seconds must hold seconds, such as 3, not '$usage_seconds'" >&2
                exit 2
            fi
            sleep "$usage_seconds"
        fi
        if [ -f "$usage_file" ]; then
            metadata=$(jq -c . "$usage_file")
        else
            metadata=$(jq -cn '
                def ahead($seconds): now + $seconds | floor | todate;
                {subscription_type: "pro", rate_limits_available: true, rate_limits: {
                    five_hour: {utilization: 25, resets_at: ahead(3 * 3600)},
                    seven_day: {utilization: 40, resets_at: ahead(4 * 86400)}}}')
        fi
    elif [ "$subtype" = get_context_usage ]; then
        # The context report, as Claude Code 2.1 answers it: totalTokens,
        # isAutoCompactEnabled, maxTokens (the auto-compaction window while
        # that is on) and autoCompactThreshold, where compaction starts. The
        # model's whole window comes from a result's modelUsage. By default
        # the total is what a reply's own usage comes to.
        if [ -f "$config/fixture-context-usage.json" ]; then
            metadata=$(jq -c . "$config/fixture-context-usage.json")
        else
            metadata='{"totalTokens":58000,"maxTokens":200000,"isAutoCompactEnabled":true,"autoCompactThreshold":167000}'
        fi
    elif [ "$subtype" = set_permission_mode ]; then
        requested_mode=$(printf '%s' "$frame" | jq -r '.request.mode // "default"')
        [ "$requested_mode/$allows_bypass" = bypassPermissions/false ] || current_mode=$requested_mode
    elif [ "$subtype" = background_tasks ]; then
        # The move itself is in the frames, which wait for this release.
        tool=$(printf '%s' "$frame" | jq -r '.request.tool_use_id // ""')
        metadata='{"backgrounded":false}'
        if [[ $tool =~ ^[A-Za-z0-9_-]+$ && " $open_tools " == *" $tool "* ]]; then
            metadata='{"backgrounded":true}'
            : > "$config/fixture-release.backgrounded-$tool"
        fi
        log_turn "background_tasks $tool"
    elif [ "$subtype" = set_model ]; then
        model=$(printf '%s' "$frame" | jq -r '.request.model // "haiku"')
    elif [ "$subtype" = apply_flag_settings ] && [ "$fast_fixture" = 1 ]; then
        requested=$(printf '%s' "$frame" | jq -r '.request.settings.fastMode // false')
        if [ "$requested" = true ]; then fast=on; else fast=off; fi
        metadata=$(jq -cn --arg fast "$fast" '{fast_mode_state:$fast}')
    fi
    response=$(jq -cn --arg id "$id" --argjson metadata "$metadata" \
        '{type:"control_response",response:{subtype:"success",request_id:$id,response:$metadata}}')
    refused_usage=$refused_login
    [ -s "$refused_usage" ] || refused_usage=$config/fixture-usage-refused
    if [ "$subtype" = get_usage ] && [ -s "$refused_usage" ]; then
        response=$(jq -cn --arg id "$id" --rawfile error "$refused_usage" \
            '{type:"control_response",response:{subtype:"error",request_id:$id,error:($error | sub("\\s+$"; ""))}}')
    fi
    if [ "$subtype" = set_permission_mode ] && [ "$requested_mode/$allows_bypass" = bypassPermissions/false ]; then
        response=$(jq -cn --arg id "$id" \
            '{type:"control_response",response:{subtype:"error",request_id:$id,error:"Cannot set permission mode to bypassPermissions because the session was not launched with --dangerously-skip-permissions",error_code:"bypass_not_launched"}}')
    fi
    [ -n "$late" ] || printf '%s\n' "$response"
    case $subtype in
        cancel_async_message)
            uuid=$(printf '%s' "$frame" | jq -r '.request.message_uuid')
            forget_queued "$uuid"
            jq -cn --arg uuid "$uuid" \
                '{type:"command_lifecycle",command_uuid:$uuid,state:"cancelled"}'
            ;;
        stop_task)
            task=$(printf '%s' "$frame" | jq -r '.request.task_id')
            # Optional slow end: while fixture-stop-task-seconds holds
            # seconds, the task ends only that long after the answer, as a
            # command slow to exit does. Nothing else is read meanwhile.
            if [ -s "$config/fixture-stop-task-seconds" ]; then
                late=$(head -n 1 "$config/fixture-stop-task-seconds")
                if ! [[ $late =~ ^([0-9]+([.][0-9]*)?|[.][0-9]+)$ ]]; then
                    printf '%s\n' "fixture: fixture-stop-task-seconds must hold seconds, such as 4 or 2.5, not '$late'" >&2
                    exit 2
                fi
                sleep "$late"
            fi
            case " $background_agents " in
                *" ${task#fixture-task-} "*) stop_agent "${task#fixture-task-}" ;;
                # Any other task, such as one fixture-frames.jsonl
                # started, has already sent its notice: Claude Code
                # 2.1.296 answers a stop for an agent waiting on its
                # own background work by patching it killed, with no
                # further notice.
                *) jq -cn --arg task "$task" \
                    '{type:"system",subtype:"task_updated",uuid:("fixture-"+$task+"-killed"),task_id:$task,patch:{status:"killed"}}'
                    # A command also leaves the list of what still runs.
                    if [ -n "$running_tasks" ]; then
                        running_tasks=$(jq -c --arg task "$task" \
                            '.uuid += "-stopped" | .tasks |= map(select(.task_id != $task))' <<< "$running_tasks")
                        printf '%s\n' "$running_tasks"
                    fi
                    ;;
            esac
            ;;
        interrupt)
            # Optional: while fixture-stop-takes-steers exists, the turn
            # being stopped takes in the "next" input it holds, as Claude
            # Code 2.1.325 folds a steer into a turn it aborts. The message
            # is recorded ahead of the stop, nothing says it started, and the
            # answer no longer lists it as queued.
            if [ "$busy" = true ] && [ -e "$config/fixture-stop-takes-steers" ]; then
                for queued in "${queued_frames[@]}"; do
                    [ "$(printf '%s' "$queued" | jq -r '.priority // empty')" != next ] ||
                        persist_record "$queued"
                done
            fi
            queued_frames=()
            # Claude Code 2.1.323 and later leave them at work when asked to.
            if [ "$(printf '%s' "$frame" | jq -r '.request.spare_background_tasks // false')" != true ]; then
                for tool in $background_agents; do stop_agent "$tool"; done
            fi
            if [ "$busy" = true ]; then
                end_turn
                log_turn interrupted
                if [ -e "$config/fixture-stop-without-record" ]; then
                    open_tools=
                    late_answer "$response" "$late"
                    jq -cn --arg session "$session" --arg turn "$turn" \
                        '{type:"result",uuid:("fixture-result-"+$turn),subtype:"success",is_error:false,session_id:$session}'
                    session_idle
                else
                    record_stop "$response" "$late"
                fi
            fi
            ;;
        send_now)
            # Subagents keep running: only the main turn makes way.
            [ "$answer" = nothing_waiting ] && return 0
            # The compaction's end starts what is queued.
            [ "$compacting" = 1 ] && return 0
            sleep "$send_now_delay"
            end_turn
            settle_at=
            if [ "$answer" = stopped ]; then
                record_stop
            else
                # Claude Code 2.1.296 ends the turn it cut short as a success, as it
                # does when a running call is moved to the background.
                jq -cn --arg session "$session" --arg turn "$turn" \
                    '{type:"result",uuid:("fixture-result-"+$turn),subtype:"success",is_error:false,
                      terminal_reason:"aborted_streaming",stop_reason:"tool_use",session_id:$session}'
                session_idle
            fi
            if [ "$answer" = lost ]; then
                lost_uuids+=$(printf '%s\n' "${queued_frames[@]}" | jq -r '.uuid')$'\n'
                queued_frames=()
                # Said even without fixture-session-idle: it is the only word
                # that nothing more is coming.
                [ -e "$config/fixture-session-idle" ] || emit_idle
                return 0
            fi
            deliver_queued send_now
            ;;
    esac
}

# Claude Code takes "next" input into the running turn at its next step: each
# message is replayed and started there, and the turn answers it before it
# goes on. Optional executable fixture-steer runs for each taken "next" message
# with the transcript path and turn number, the message text on stdin, and
# FIXTURE_MODE set to the session's permission mode, so steered inputs can run
# side effects before the turn marks them completed.
steer_file=$config/fixture-steer
steer_seq=0
take_steers() {
    local queued uuid steer_prompt steer_id kept=() taken=()
    for queued in "${queued_frames[@]}"; do
        if [ "$(printf '%s' "$queued" | jq -r '.priority // empty')" = next ]; then
            taken+=("$queued")
        else
            kept+=("$queued")
        fi
    done
    [ "${#taken[@]}" -gt 0 ] || return 0
    queued_frames=("${kept[@]}")
    for queued in "${taken[@]}"; do
        uuid=$(printf '%s' "$queued" | jq -r '.uuid')
        persist_record "$queued"
        printf '%s' "$queued" | jq -c '. + {isReplay: true}'
        jq -cn --arg uuid "$uuid" '{type:"command_lifecycle",command_uuid:$uuid,state:"started"}'
    done
    if [ -x "$steer_file" ]; then
        for queued in "${taken[@]}"; do
            steer_prompt=$(jq -r '.message.content | if type == "array" then map(.text // "") | join("") else . end' <<< "$queued")
            printf '%s' "$steer_prompt" | FIXTURE_MODE=$current_mode \
                "$steer_file" "$history" "$turn" 3<&- >/dev/null || {
                printf '%s\n' "fixture: $steer_file failed" >&2
                exit 2
            }
        done
    fi
    steer_seq=$((steer_seq + 1))
    if [ "$steer_seq" -eq 1 ]; then
        steer_id="fixture-steered-$turn-$frame_line"
    else
        steer_id="fixture-steered-$turn-$frame_line-$steer_seq"
    fi
    emit_record "$(jq -cn --arg id "$steer_id" \
        '{type:"assistant",uuid:$id,message:{id:$id,role:"assistant",content:[{type:"text",text:"Thanks, that changes what I do next. I\u2019ll take it into account before going on."}]}}')"
    for queued in "${taken[@]}"; do
        jq -cn --arg uuid "$(printf '%s' "$queued" | jq -r '.uuid')" \
            '{type:"command_lifecycle",command_uuid:$uuid,state:"completed"}'
    done
}

forget_queued() {
    local kept=() queued
    for queued in "${queued_frames[@]}"; do
        [ "$(printf '%s' "$queued" | jq -r '.uuid')" = "$1" ] || kept+=("$queued")
    done
    queued_frames=("${kept[@]}")
}

# The next turn takes every queued message at once, as Claude Code does after
# a Send now: each is replayed and started, and one answer completes them.
# Given send_now, the turn is the one a Send now made way for, which compacts
# first while fixture-compaction exists.
deliver_queued() {
    local queued uuid uuids=()
    turn=$((turn + 1))
    steer_seq=0
    if [ "${1:-}" = send_now ] && [ -e "$config/fixture-compaction" ] && ! auto_compact; then
        return
    fi
    log_turn started "$(printf '%s\n' "${queued_frames[@]}" | jq -sc 'map(select(type == "object"))')"
    for queued in "${queued_frames[@]}"; do
        uuid=$(printf '%s' "$queued" | jq -r '.uuid')
        uuids+=("$uuid")
        persist_record "$queued"
        printf '%s' "$queued" | jq -c '. + {isReplay: true}'
        jq -cn --arg uuid "$uuid" '{type:"command_lifecycle",command_uuid:$uuid,state:"started"}'
    done
    queued_frames=()
    assistant=$(jq -cn --arg turn "$turn" \
        '{type:"assistant",uuid:("fixture-message-"+$turn),message:{id:("fixture-message-"+$turn),role:"assistant",content:[{type:"text",text:"Got it. Your note reached me while the last step was still running, so I\u2019m picking it up now."}],usage:{input_tokens:4200,cache_read_input_tokens:53800,output_tokens:40}}}')
    persist_record "$assistant"
    printf '%s\n' "$assistant"
    if [ -e "$config/fixture-stop-before-queued-turn" ]; then
        # Keep the queued turn running so the scene can stop it as well.
        busy=true
        return
    fi
    for uuid in "${uuids[@]}"; do
        jq -cn --arg uuid "$uuid" '{type:"command_lifecycle",command_uuid:$uuid,state:"completed"}'
    done
    # A compaction marked the turn busy; its result ends it.
    end_turn
    jq -cn --arg session "$session" --arg turn "$turn" \
        '{type:"result",uuid:("fixture-result-"+$turn),subtype:"success",is_error:false,terminal_reason:"completed",session_id:$session}'
    log_turn succeeded
    session_idle
}

# With home/.claude/fixture-session-idle, a main turn's result is followed by
# the session_state_changed idle frame Claude Code 2.1 sends once it is idle.
session_idle() {
    [ -e "$config/fixture-session-idle" ] || return 0
    emit_idle
}

emit_idle() {
    jq -cn --arg session "$session" \
        '{type:"system",subtype:"session_state_changed",state:"idle",session_id:$session}'
}

# Claude Code 2.1's record of a stop, as its sdk-cli transcripts and its
# 2.1.317 stream hold it: a replayed call still running gets a result worded
# as the person declining it, then a user message says the request was
# interrupted, and the turn ends with an error result. Both messages are
# recorded in the history. A late answer to the Stop, $1 sent $2 seconds
# after the record, comes before the result.
open_tools=
record_stop() {
    local tool marker="[Request interrupted by user]" reason=aborted_streaming stop=null
    for tool in $open_tools; do
        reason=aborted_tools
        stop=tool_use
        emit_record "$(jq -cn --arg turn "$turn" --arg tool "$tool" \
            '{type:"user",uuid:("fixture-stop-result-"+$turn+"-"+$tool),tool_use_result:"User rejected tool use",message:{role:"user",content:[{type:"tool_result",tool_use_id:$tool,is_error:true,content:"The user doesn'"'"'t want to proceed with this tool use. The tool use was rejected (eg. if it was a file edit, the new_string was NOT written to the file). STOP what you are doing and wait for the user to tell you how to proceed."}]}}')"
        marker="[Request interrupted by user for tool use]"
    done
    open_tools=
    emit_record "$(jq -cn --arg turn "$turn" --arg text "$marker" \
        '{type:"user",uuid:("fixture-stop-"+$turn),message:{role:"user",content:[{type:"text",text:$text}]}}')"
    late_answer "${1:-}" "${2:-}"
    # Claude Code 2.1.317 names why the turn ended and adds a diagnostic.
    jq -cn --arg session "$session" --arg turn "$turn" --arg reason "$reason" --arg stop "$stop" \
        '{type:"result",uuid:("fixture-result-"+$turn),subtype:"error_during_execution",is_error:true,
          terminal_reason:$reason,stop_reason:(if $stop == "null" then null else $stop end),
          errors:["[ede_diagnostic] result_type=user last_content_type=n/a stop_reason="+$stop],session_id:$session}'
    session_idle
}

# Sends answer $1 to a Stop $2 seconds from now, when $2 is set.
late_answer() {
    [ -n "$2" ] || return 0
    sleep "$2"
    printf '%s\n' "$1"
}

# While fixture-queue-seconds holds seconds, a message sent during a turn is
# said to be queued only that long after it arrives, as a provider slow to
# acknowledge it does; nothing else is read meanwhile.
queue_user() {
    local uuid delay
    uuid=$(printf '%s' "$1" | jq -r '.uuid')
    queued_frames+=("$1")
    if [ -s "$config/fixture-queue-seconds" ]; then
        delay=$(head -n 1 "$config/fixture-queue-seconds")
        case $delay in
            '' | *[!0-9.]* | *.*.* | .)
                printf '%s\n' "fixture: fixture-queue-seconds must hold seconds, such as 5 or 1.5, not '$delay'" >&2
                exit 2
                ;;
        esac
        sleep "$delay"
    fi
    jq -cn --arg uuid "$uuid" \
        '{type:"command_lifecycle",command_uuid:$uuid,state:"queued"}'
}

# Incoming controls do not restart the emission deadline. stdout and transcript
# writes stay in this shell, so interruption cannot race a background writer.
wait_stream_input() {
    # Its own frame: a replay waits here while still holding the one it is on.
    local now=${EPOCHREALTIME/./} deadline remaining timeout kind frame
    local delay_us=${1:-$stream_delay_us} eof_mode=${2:-finish}
    deadline=$((now + delay_us))
    while :; do
        now=${EPOCHREALTIME/./}
        remaining=$((deadline - now))
        if [ "$remaining" -le 0 ]; then
            # read -t 0 only checks availability; it consumes nothing. Give
            # already-ready input a bounded read even with a zero chunk delay.
            if [ "$input_eof" = true ] || ! IFS= read -r -u 3 -t 0; then break; fi
            timeout=0.001
        else
            printf -v timeout '%d.%06d' "$((remaining / 1000000))" "$((remaining % 1000000))"
        fi
        if [ "$input_eof" = true ]; then
            if [ "$eof_mode" = cancel ]; then end_turn; return 1; fi
            sleep "$timeout"
            break
        fi
        if read_frame "$timeout"; then
            kind=$(printf '%s' "$frame" | jq -r '.type')
            case $kind in
                control_request) handle_control "$frame" ;;
                control_response)
                    control_answer=$frame
                    settle_control "$(jq -c '.response.request_id' <<< "$frame")"
                    ;;
                user) queue_user "$frame" ;;
            esac
            if [ "$busy" = false ]; then return 1; fi
        fi
        if [ "$input_eof" = true ] && [ "$eof_mode" = cancel ]; then
            end_turn
            return 1
        fi
        # A steady flow of controls must not starve the next delta.
        if [ "$remaining" -le 0 ]; then break; fi
    done
}

# Sends the text on stdin as message ID's deltas. The second argument is what
# wait_stream_input does when the input ends.
stream_text() {
    local deltas delta
    busy=true
    jq -cn --arg id "$1" '{type:"stream_event",event:{type:"message_start",message:{id:$id,role:"assistant"}}}'
    jq -cn '{type:"stream_event",event:{type:"content_block_start",index:0,content_block:{type:"text",text:""}}}'
    # Keep the loop in this shell; fd 3 still reads the provider input while
    # stdin reads the precomputed frames. No producer survives an interruption.
    # One jq renders every frame, so token-sized deltas cost no process each.
    # It cuts an array of characters: jq finds each cut in a string by reading
    # it from the start.
    deltas=$(jq -cRs --argjson chunk "$stream_chunk" \
        'explode as $text | range(0; $text | length; $chunk) as $at
        | {type:"stream_event",event:{type:"content_block_delta",index:0,delta:{type:"text_delta",text:($text[$at:$at + $chunk] | implode)}}}')
    while IFS= read -r delta; do
        # A here-string holds one empty line for no text at all.
        [ -n "$delta" ] || break
        printf '%s\n' "$delta"
        if ! wait_stream_input "$stream_delay_us" "$2"; then return 1; fi
    done <<< "$deltas"
    jq -cn '{type:"stream_event",event:{type:"content_block_stop",index:0}}'
}

# Ends the busy turn as finished, unless an interrupt ended it first.
settle_first_turn() {
    settle_at=
    if [ "$busy" = true ]; then
        end_turn
        jq -cn --arg session "$session" --arg turn "$turn" \
            '{type:"result",uuid:("fixture-result-"+$turn),subtype:"success",is_error:false,session_id:$session}'
        log_turn succeeded
        session_idle
    fi
    # Then, as Claude Code does, the next turn starts what was queued during
    # this one.
    if [ "${#queued_frames[@]}" -eq 0 ]; then return; fi
    if [ -e "$config/fixture-stop-before-queued-turn" ]; then
        # Give the reader a chance to press Stop before the queued turn starts.
        log_turn waiting_for_stop
        while [ "${#queued_frames[@]}" -gt 0 ] && read_frame 30; do
            case "$(printf '%s' "$frame" | jq -r '[.type, .request.subtype // ""] | join("/")')" in
                control_request/interrupt)
                    handle_control "$frame"
                    break
                    ;;
                control_request/*) handle_control "$frame" ;;
                control_response/) settle_control "$(jq -c '.response.request_id' <<< "$frame")" ;;
                user/) queue_user "$frame" ;;
            esac
        done
    fi
    if [ "${#queued_frames[@]}" -gt 0 ]; then deliver_queued; fi
}

# Reads the next frame, or settles the first turn when its time comes first.
next_frame() {
    local now remaining timeout
    while [ -n "$settle_at" ]; do
        now=${EPOCHREALTIME/./}
        remaining=$((settle_at - now))
        if [ "$remaining" -le 0 ] && [ -e "$config/fixture-hold-turn" ]; then
            # Held until whoever made the file has seen what it waits for.
            settle_at=$((now + 50000))
            continue
        fi
        if [ "$remaining" -le 0 ]; then
            settle_first_turn
            break
        fi
        printf -v timeout '%d.%06d' "$((remaining / 1000000))" "$((remaining % 1000000))"
        if read_frame "$timeout"; then return 0; fi
        if [ "$input_eof" = true ]; then return 1; fi
    done
    read_frame
}

# A resume can finish hydrating history before an already sent prompt
# appears. A native capture can release that one replay frame through a
# private FIFO once the restored composer is on screen.
if [ "$probe" = false ] && [ -n "$resumed" ] && [ -p "$config/fixture-late-user" ]; then
    timeout 90 cat "$config/fixture-late-user" 3<&- &
    late_user_pid=$!
    trap 'kill "$late_user_pid" 2>/dev/null || :; wait "$late_user_pid" 2>/dev/null || :' EXIT
fi

while next_frame; do
    kind=$(printf '%s' "$frame" | jq -r '.type')
    case $kind in
        control_request)
            handle_control "$frame"
            ;;
        control_response)
            # Only a proposed plan waits on an answer; see plan_turn.
            request=$(printf '%s' "$frame" | jq -r '.response.request_id // ""')
            settle_control "$(jq -c '.response.request_id' <<< "$frame")"
            case $request in
                fixture-plan-*) plan_answered "$request" "$(printf '%s' "$frame" | jq -c '.response.response // {}')" ;;
            esac
            ;;
        user)
            uuid=$(printf '%s' "$frame" | jq -r '.uuid')
            if [ "$busy" = true ]; then
                queue_user "$frame"
            elif [ "$(printf '%s' "$frame" | jq -r '.message.content | if type == "array" then map(.text // "") | join("") else . end')" = /compact ]; then
                turn=$((turn + 1))
                steer_seq=0
                compact_turn
            else
                turn=$((turn + 1))
                steer_seq=0
                log_turn started "[$frame]"
                persist_record "$frame"
                if [ -f "$frames_file" ] && [ -e "$config/fixture-frames-before-start" ]; then
                    frames_turn "$uuid"
                    continue
                fi
                printf '%s\n' "$frame"
                jq -cn --arg uuid "$uuid" \
                    '{type:"command_lifecycle",command_uuid:$uuid,state:"started"}'
                model_report=true
                if [ -f "$config/fixture-unconfirmed-model" ]; then model_report=false; fi
                jq -cn --arg version "$claude_version" --arg session "$session" --arg model "$(resolved_model)" --argjson reported "$model_report" --argjson send_now "$send_now" \
                    '{type:"system",subtype:"init",session_id:$session,claude_code_version:$version} + (if $reported then {model:$model} else {} end)
                    + (if $send_now == 1 then {capabilities:["interrupt_send_now_v1"]} else {} end)'
                if [ -n "$task_scene" ]; then
                    task_receipt_turn
                    end_turn
                    continue
                fi
                # A refused sign-in, as Claude Code reports one: a message
                # marked with the error's code, which the transcript keeps,
                # and the result that repeats its text.
                if [ -s "$refused_login" ]; then
                    refusal=$(jq -Rs 'sub("\\s+$"; "")' "$refused_login")
                    emit_record "$(jq -cn --arg uuid "$uuid" --argjson text "$refusal" \
                        '{type:"assistant",uuid:("fixture-refused-"+$uuid),error:"authentication_failed",isApiErrorMessage:true,message:{id:("fixture-refused-"+$uuid),model:"<synthetic>",role:"assistant",content:[{type:"text",text:$text}]}}')"
                    jq -cn --arg session "$session" --arg uuid "$uuid" --argjson text "$refusal" \
                        '{type:"result",uuid:("fixture-result-"+$uuid),subtype:"success",is_error:true,result:$text,session_id:$session}'
                    end_turn
                    continue
                fi
                # Optional provider failure for a prompt with an image, settled
                # before any reply as an expired login does.
                if [ -s "$config/fixture-image-prompt-error" ] &&
                    printf '%s' "$frame" | jq -e '.message.content | arrays | any(.type == "image")' >/dev/null; then
                    jq -cn --arg session "$session" --arg turn "$turn" --rawfile error "$config/fixture-image-prompt-error" \
                        '{type:"result",uuid:("fixture-result-"+$turn),subtype:"error_during_execution",is_error:true,errors:[$error | sub("\\s+$"; "")],session_id:$session}'
                    continue
                fi
                # Optional provider failure after a reply, a background command's
                # completion notice and the work it prompted.
                if [ -s "$config/fixture-delivery-error" ]; then
                    emit_record "$(jq -cn --arg turn "$turn" '{type:"assistant",uuid:("fixture-delivery-reply-"+$turn),message:{id:("fixture-delivery-reply-"+$turn),role:"assistant",content:[{type:"text",text:"I started the test suite in the background."}]}}')"
                    emit_record "$(jq -cn --arg turn "$turn" '{type:"user",uuid:("fixture-delivery-notice-"+$turn),origin:{kind:"task-notification"},message:{role:"user",content:("<task-notification>\n<task-id>fixture-"+$turn+"</task-id>\n<status>completed</status>\n<summary>Background command \"Run tests\" completed (exit code 0)</summary>\n</task-notification>")}}')"
                    emit_record "$(jq -cn --arg turn "$turn" '{type:"assistant",uuid:("fixture-delivery-followup-"+$turn),message:{id:("fixture-delivery-followup-"+$turn),role:"assistant",content:[{type:"text",text:"The tests finished. Reviewing their output now."}]}}')"
                    jq -cn --arg session "$session" --arg turn "$turn" --rawfile error "$config/fixture-delivery-error" \
                        '{type:"result",uuid:("fixture-result-"+$turn),subtype:"error_during_execution",is_error:true,errors:[$error | sub("\\s+$"; "")],session_id:$session}'
                    continue
                fi
                # Optional provider death mid-turn, as when the system runs
                # out of memory: the next prompt gets the start of an answer,
                # then the provider kills itself with SIGKILL. The switch is
                # consumed first, so a resumed provider answers normally.
                if [ "$probe" = false ] && [ -e "$config/fixture-stop-on-prompt" ]; then
                    rm -f "$config/fixture-stop-on-prompt"
                    emit_record "$(jq -cn --arg turn "$turn" '{type:"assistant",uuid:("fixture-stopping-"+$turn),message:{id:("fixture-stopping-"+$turn),role:"assistant",content:[{type:"text",text:"Starting the full evaluation run now; this step needs a lot of memory."}]}}')"
                    kill -KILL $$
                fi
                if [ -f "$plan_file" ]; then
                    plan_turn
                    continue
                fi
                if [ "$verbosity" = 1 ]; then verbosity_turn; fi
                if [ "$subagents" = 1 ]; then subagents_turn; fi
                if [ -f "$tools_file" ]; then tools_turn; fi
                if [ -n "$long_history" ] && [ "$turn" -eq 1 ]; then long_history_turn; fi
                if [ -x "$work_file" ]; then
                    work_turn "$uuid" "$(jq -r '.message.content | if type == "array" then map(.text // "") | join("") else . end' <<< "$frame")"
                    if [ "$frames_ended" = 1 ]; then continue; fi
                elif [ -f "$frames_file" ]; then
                    frames_turn "$uuid"
                    if [ "$frames_ended" = 1 ]; then continue; fi
                fi
                taken=$once_file.$$
                if mv "$once_file" "$taken" 2>/dev/null; then
                    run_turn "$taken"
                    rm -f "$taken"
                elif [ -s "$run_file" ]; then
                    run_turn "$run_file"
                fi
                if [ -f "$fixture_image" ]; then image_turn; fi
                # A Markdown file in the config directory can stand in for the
                # answer, so rendering and long-transcript checks need no live
                # provider.
                # jq reads the file itself: an answer over 128 KiB exceeds the
                # kernel's limit for a single command-line argument.
                reply=$config/fixture-reply.md
                [ -f "$reply" ] || reply=/dev/null
                # Optionally stream the answer as Claude does, in text deltas
                # before the final record, so a long answer grows across cuts.
                if [ "$stream_reply" = 1 ] && [ -s "$reply" ]; then
                    if ! stream_text "fixture-message-$turn" finish < "$reply"; then continue; fi
                elif [ -f "$config/fixture-ephemeral-5m-cache" ]; then
                    jq -cn --arg id "fixture-message-$turn" \
                        '{type:"stream_event",event:{type:"message_start",message:{id:$id,role:"assistant",usage:{input_tokens:4200,cache_creation_input_tokens:4200,cache_read_input_tokens:0,cache_creation:{ephemeral_5m_input_tokens:4200}}}}}'
                fi
                assistant=$(jq -cn --arg turn "$turn" --rawfile text "$reply" \
                    --arg default "I’m checking the submission logs and comparing the failed run with the last successful version." \
                    '{type:"assistant",uuid:("fixture-message-"+$turn),message:{id:("fixture-message-"+$turn),role:"assistant",content:[{type:"text",text:(if $text == "" then $default else $text end)}],usage:{input_tokens:4200,cache_read_input_tokens:53800,output_tokens:180}}}')
                persist_record "$assistant"
                printf '%s\n' "$assistant"
                if [ -n "$turn_seconds" ]; then
                    busy=true
                    settle_at=$((${EPOCHREALTIME/./} + turn_seconds * 1000000))
                elif [ "$turn" -eq 1 ]; then
                    busy=true
                    if [ -n "$first_turn_seconds" ]; then
                        settle_at=$((${EPOCHREALTIME/./} + first_turn_seconds * 1000000))
                    fi
                else
                    end_turn
                    jq -cn --arg session "$session" --arg turn "$turn" \
                        '{type:"result",uuid:("fixture-result-"+$turn),subtype:"success",is_error:false,session_id:$session}'
                    log_turn succeeded
                    session_idle
                fi
            fi
            ;;
    esac
done
# A side answer still waiting goes with the provider.
for job in $(jobs -p); do
    pkill -P "$job" 2>/dev/null || true
    kill "$job" 2>/dev/null || true
done
