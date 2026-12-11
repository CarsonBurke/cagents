#!/bin/sh
set -eu
. "$(dirname -- "$(readlink -f -- "$0")")/lib/fixture-home.sh"
require_fixture_home CLAUDE_CONFIG_DIR
require_fixture_home HOME
require_fixture_home HOME "$HOME/.."
session=aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa
conversation=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    --session-id|--resume) shift; session=$1; conversation=1 ;;
    --session-id=*|--resume=*) session=${1#*=}; conversation=1 ;;
  esac
  shift
done
# Records each conversation the provider serves. The daemon also reads
# account usage while it hosts agents, on its own schedule, with `auth
# status` and a sessionless usage reader; those are not conversations.
[ "$conversation" = 0 ] || printf 'spawn\n' >> "$HOME/../spawns"
n=0
held=0
complete() {
  printf '{"type":"assistant","uuid":"message-%s","message":{"id":"message-%s","role":"assistant","content":[{"type":"text","text":"CONSOLE_RESULT_%s"}],"usage":{"input_tokens":7,"output_tokens":3}}}\n' "$n" "$n" "$n"
  printf '{"type":"result","uuid":"result-%s","subtype":"success","is_error":false,"session_id":"%s","usage":{"input_tokens":7,"output_tokens":3}}\n' "$n" "$session"
}
while IFS= read -r frame; do
  case "$frame" in
    *'"type":"control_request"'*)
      id=${frame#*'"request_id":"'}; id=${id%%'"'*}
      case "$frame" in
        *'"subtype":"interrupt"'*)
          # A turn held for an update answers its interrupt only once told
          # to, as a provider still stopping when its daemon is lost does.
          if [ "$held" = 1 ]; then
            held=0
            : > "$HOME/../interrupt-received"
            attempts=0
            while [ ! -e "$HOME/../interrupt-release" ]; do
              attempts=$((attempts + 1))
              [ "$attempts" -lt 3000 ] || exit 1
              sleep 0.01
            done
            printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$id"
            printf '{"type":"result","uuid":"interrupted-%s","subtype":"success","is_error":false,"terminal_reason":"aborted_streaming","session_id":"%s"}\n' "$n" "$session"
            continue
          fi
          ;;
      esac
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$id"
      case "$frame" in
        *'"subtype":"interrupt"'*)
          printf '{"type":"control_cancel_request","request_id":"console-approval"}\n'
          printf '{"type":"result","uuid":"interrupted-%s","subtype":"success","is_error":false,"session_id":"%s"}\n' "$n" "$session"
          ;;
      esac
      ;;
    *'"type":"user"'*)
      n=$((n + 1))
      printf 'prompt\n' >> "$HOME/../prompts"
      # Records, in order, the turn an update stops, the prompt carrying it
      # on, and each queued prompt.
      case "$frame" in
        *HOLD_FOR_UPDATE*)
          printf 'original\n' >> "$HOME/../order"
          held=1
          : > "$HOME/../turn-open"
          continue
          ;;
        *'carry on with the task from where you left off'*)
          printf 'continue\n' >> "$HOME/../order"
          complete
          continue
          ;;
        *QUEUE_ORDER_*)
          order=${frame#*QUEUE_ORDER_}
          printf '%s\n' "${order%%[!0-9]*}" >> "$HOME/../order"
          complete
          continue
          ;;
      esac
      if [ "$n" -eq 1 ]; then
        printf '{"type":"control_request","request_id":"console-approval","request":{"subtype":"can_use_tool","tool_name":"Bash","tool_use_id":"tool-1","input":{"command":"echo owned-fixture"}}}\n'
      else
        complete
      fi
      ;;
    *'"type":"control_response"'*)
      case "$frame" in *'"behavior":"allow"'*) complete ;; *) exit 19 ;; esac
      ;;
  esac
done
