#!/bin/bash
# With a native-evidence session running, "seed" gives the fixture project a
# remote whose main has two commits its local main lacks. Open its New
# worktree dialog, name a branch, and enter "main" as the base.
set -euo pipefail
here=$(cd -- "$(dirname -- "$0")/../.." && pwd)
evidence() { "${CAGENTS_EVIDENCE_TOOL:-$here/scripts/native-evidence}" "$@"; }

[ "${1:-}" = seed ] || { echo "usage: $0 seed" >&2; exit 2; }

evidence env sh -eu -c '
    . "$CAGENTS_EVIDENCE_FIXTURE/bin/lib/fixture-home.sh"
    project=$CAGENTS_EVIDENCE_FIXTURE/home/project
    remote=$CAGENTS_EVIDENCE_FIXTURE/worktree-base-upstream.git
    require_fixture_home CAGENTS_EVIDENCE_FIXTURE "$project"
    require_fixture_home CAGENTS_EVIDENCE_FIXTURE "$remote"
    cd "$project"
    export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
    export GIT_AUTHOR_NAME=Fixture GIT_COMMITTER_NAME=Fixture
    export GIT_AUTHOR_EMAIL=fixture@example.invalid GIT_COMMITTER_EMAIL=fixture@example.invalid
    export GIT_AUTHOR_DATE=2026-11-17T15:00:00Z GIT_COMMITTER_DATE=2026-11-17T15:00:00Z
    git show-ref -q --verify refs/heads/main || git branch main
    git init -q --bare -b main "$remote"
    git remote add origin "$remote"
    tip=$(git rev-parse main)
    for message in "Cache settings per locale" "Describe cache settings"; do
        tip=$(git commit-tree -p "$tip" -m "$message" "$tip^{tree}")
    done
    git push -q origin "$tip:refs/heads/main"
    git fetch -q origin
    git remote set-head origin main
    git rev-list --left-right --count main...origin/main
'
evidence cli project open '{fixture}/home/project' >/dev/null
