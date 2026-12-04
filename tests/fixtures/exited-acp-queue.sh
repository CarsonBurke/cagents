#!/bin/sh
set -eu
. "$(dirname -- "$0")/lib/fixture-home.sh"
require_fixture_home HOME
require_fixture_home PWD "$(pwd -P)"

while IFS= read -r frame; do
    case "$frame" in
        *'"method":"initialize"'*)
            printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{}}}' ;;
        *'"method":"session/new"'*)
            printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"ended-acp-conversation"}}' ;;
        *'"method":"session/prompt"'*)
            [ ! -f received-prompt ] || exit 10
            : > received-prompt ;;
        *'"method":"session/cancel"'*)
            : > received-close
            exit 0 ;;
    esac
done
