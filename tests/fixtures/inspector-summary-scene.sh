#!/bin/bash
# With a native-evidence session running, use "seed" to open a chat whose
# inspector shows a dirty worktree with one commit to push. "up-to-date"
# leaves the file changes in place while making the upstream match HEAD.
set -euo pipefail
here=$(cd -- "$(dirname -- "$0")/../.." && pwd)
evidence() { "${CAGENTS_EVIDENCE_TOOL:-$here/scripts/native-evidence}" "$@"; }

case ${1:-} in
    seed|up-to-date)
        evidence env sh -eu -c '
            . "$CAGENTS_EVIDENCE_FIXTURE/bin/lib/fixture-home.sh"
            project=$CAGENTS_EVIDENCE_FIXTURE/home/project
            remote=$CAGENTS_EVIDENCE_FIXTURE/inspector-upstream.git
            require_fixture_home CAGENTS_EVIDENCE_FIXTURE "$project"
            require_fixture_home CAGENTS_EVIDENCE_FIXTURE "$remote"
            cd "$project"
            export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
            export GIT_AUTHOR_NAME=Fixture GIT_COMMITTER_NAME=Fixture
            export GIT_AUTHOR_EMAIL=fixture@example.invalid GIT_COMMITTER_EMAIL=fixture@example.invalid
            export GIT_AUTHOR_DATE=2026-11-17T15:00:00Z GIT_COMMITTER_DATE=2026-11-17T15:00:00Z
            upstream=feature/some-long-branch-name-for-cache-settings
            if [ "$1" = up-to-date ]; then
                git update-ref "refs/remotes/origin/$upstream" HEAD
                exit
            fi
            git init -q --bare "$remote"
            git remote add origin "$remote"
            git push -qu origin "HEAD:refs/heads/$upstream"
            printf "# Cache settings\n\nRequests use the default cache.\n" > cache.md
            git add cache.md
            git commit -qm "Describe cache settings"
            printf "# Cache settings\n\nRequests use the workspace cache.\n\nSet a cache key per locale.\n" > cache.md
        ' sh "$1"
        ;;
    *) echo "usage: $0 seed|up-to-date" >&2; exit 2 ;;
esac

if [ "$1" = seed ]; then
    project='{fixture}/home/project'
    evidence cli project open "$project" >/dev/null
    channel=$(evidence cli --json channel spawn --repository "$project" --title 'Cache settings' |
        python3 -c 'import json, sys; print(json.load(sys.stdin)["data"]["channel"]["id"])')
    evidence cli --json agent spawn --provider claude --model haiku --surface chat \
        --repository "$project" --channel "$channel" \
        --prompt 'Review the cache settings.' >/dev/null
fi
