#!/bin/sh
# A folder at the path of a tracked file or submodule. The worktree is clean by
# now, so it is a submodule's, and an empty one isn't checked out.
set -eu
for path do
    target="$CAGENTS_PR_WORKTREE_FD/$path"
    if [ -d "$target" ] && [ ! -L "$target" ] && [ -n "$(/bin/ls -A "$target")" ]; then
        printf '%s\n' "The PR replaces the submodule $path with a file, which would delete the Git repository in its folder. Move what is in the folder away first, and leave it empty." >&2
        exit 1
    fi
done
