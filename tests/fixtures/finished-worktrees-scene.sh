#!/bin/bash
# Whether cagents deletes finished worktrees, and only those: a throwaway
# repository with one worktree for each reason to keep one, and two that must go.
#
# Runs in a native-evidence session started with --limit 1800, and takes up to
# 28 minutes: the daemon first looks ten minutes after it starts. That daemon
# is replaced with one a day ahead (later-clock.c), as nothing younger is
# touched. finished-worktrees-scene/judge.py says what is expected of each.
#
# Everything is in the task's logs/finished-worktrees/: report.txt, daemon.log,
# and before/ and after/ with a hash of every file. Fails if anything differs.
set -euo pipefail
here=$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")
. "$here/lib/fixture-home.sh"
export CAGENTS_EVIDENCE_TOOL=${CAGENTS_EVIDENCE_TOOL:-$here/../../scripts/native-evidence}
evidence() { "$CAGENTS_EVIDENCE_TOOL" --task "$CAGENTS_EVIDENCE_TASK" "$@"; }
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
fx=$CAGENTS_EVIDENCE_TASK/fixture
require_fixture_home CLAUDE_CONFIG_DIR "$fx/home/.claude"
frames=$fx/home/.claude/fixture-frames.jsonl
turns=$fx/home/.claude/fixture-turns.jsonl
. "$here/lib/scene-agents.sh"

out=$CAGENTS_EVIDENCE_TASK/logs/finished-worktrees
if [ -e "$out" ] || [ -e "$fx/home/parcel" ]; then
    echo "$out or its repository is there already; start the session afresh and move the logs" >&2
    exit 2
fi
mkdir -p "$out"
log=$out/daemon.log
later=$((26 * 60 * 60))
note() { printf '%4d s  %s\n' "$SECONDS" "$*" | tee -a "$out/scene.txt"; }
judge() { /usr/bin/python3 -I "$here/finished-worktrees-scene/judge.py" "$1" "$repository" "${@:2}"; }

# Nobody's own settings, and no network: origin is a folder.
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 GIT_ALLOW_PROTOCOL=file
export GIT_AUTHOR_NAME=Fixture GIT_AUTHOR_EMAIL=fixture@example.invalid
export GIT_COMMITTER_NAME=Fixture GIT_COMMITTER_EMAIL=fixture@example.invalid
bare=$(realpath "$fx/home")/parcel-origin.git
repository=$(realpath "$fx/home")/parcel
trees=$repository/.worktrees
remote=https://github.com/octo-org/parcel

git init -q --bare -b main "$bare"
git init -q -b main "$repository"
cd "$repository"
# GitHub by name, for the pull requests, and the folder for what Git does.
git remote add origin "$remote"
git config "url.file://$bare.insteadOf" "$remote"
printf '%s\n' '# Parcel' >README.md
printf '%s\n' 'node_modules/' '.env' '*.local' >.gitignore
echo '.worktrees/' >>"$repository/.git/info/exclude"
git add README.md .gitignore
git commit -qm 'Start'
git push -q origin main main:release
git remote set-head origin main

# finished NAME [BASE]: a worktree whose branch is merged in origin's BASE.
pulls=()
finished() {
    local name=$1 base=${2:-main} tree=$trees/$1
    git worktree add -q -b "try/$name" "$tree" main
    mkdir -p "$tree/notes"
    echo "About $name." >"$tree/notes/$name.md"
    git -C "$tree" add notes
    git -C "$tree" commit -qm "Add a note about $name"
    git push -q origin "try/$name"
    if [ "$base" = main ]; then
        git merge -q --no-ff -m "Merge try/$name" "try/$name"
        git push -q origin main
    else
        git push -q origin "try/$name:$base"
    fi
    pulls+=("$name" "$(git rev-parse "try/$name")" "$base")
}

# The fixture's GitHub: each branch's pull request, merged at its commit.
publish() {
    /usr/bin/python3 -I - "$fx/home/.config" "$remote" "${pulls[@]}" <<'PY'
import json, os, sys, time
config, remote, *rows = sys.argv[1:]
now = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
seeds = [{
    "id": f"PR_parcel{number}", "number": number, "title": f"Add a note about {name}", "body": "",
    "state": "MERGED", "isDraft": False, "headRefName": f"try/{name}", "headRefOid": head, "baseRefName": base,
    "headRepositoryOwner": {"login": "octo-org"}, "headRepository": {"name": "parcel"},
    "author": {"login": "fixture"}, "createdAt": now, "updatedAt": now, "mergedAt": now, "closedAt": now,
    "url": f"{remote}/pull/{number}", "labels": [], "mergeable": "UNKNOWN", "mergeStateStatus": "UNKNOWN",
    "reviewDecision": None, "statusCheckRollup": [], "additions": 1, "deletions": 0, "changedFiles": 1,
} for number, (name, head, base) in enumerate(zip(rows[::3], rows[1::3], rows[2::3]), 1)]
os.makedirs(config, exist_ok=True)
path = f"{config}/fixture-forge-prs.json"
with open(path + ".next", "w") as file:
    json.dump(seeds, file)
os.replace(path + ".next", path)
open(f"{config}/fixture-forge", "a").close()
PY
}

for name in plain node-modules modified staged untracked env-file build-file stash pinned locked terminal agent \
    process later-commit today nested; do
    finished "$name"
done
finished other-base release

mkdir -p "$trees/node-modules/node_modules/left" "$trees/nested/node_modules/tool" "$trees/build-file/build"
echo 'module.exports = 1' >"$trees/node-modules/node_modules/left/index.js"
echo 'Half a sentence' >>"$trees/modified/README.md"
echo 'Half a sentence' >>"$trees/staged/README.md"
git -C "$trees/staged" add README.md
echo 'Not added yet' >"$trees/untracked/draft.md"
echo 'TOKEN=invented' >"$trees/env-file/.env"
echo 'port = 4000' >"$trees/build-file/build/settings.local"
echo 'Set aside' >>"$trees/stash/README.md"
git -C "$trees/stash" stash push -q -m 'Set aside'
echo 'And one more' >>"$trees/later-commit/notes/later-commit.md"
git -C "$trees/later-commit" commit -qam 'Say one thing more'
git init -q -b main "$trees/nested/node_modules/tool"
echo 'Only here' >"$trees/nested/node_modules/tool/work.md"
git -C "$trees/nested/node_modules/tool" add work.md
git -C "$trees/nested/node_modules/tool" commit -qm 'Work that is nowhere else'
git worktree lock --reason 'on a disk that comes and goes' "$trees/locked"
publish
note "the repository has $(git worktree list | wc -l) checkouts"

evidence cli project open "$repository" >/dev/null
# An agent that has stopped, whose saved pane still names its worktree. It
# stops here, so that the later daemon finds this a day ago.
agent finished "$trees/agent"
sleep 3
for process in /proc/[0-9]*; do
    [ "$(readlink "$process/cwd" 2>/dev/null)" = "$trees/agent" ] || continue
    case $(cat "$process/comm" 2>/dev/null) in cagents*) ;; *) kill "${process#/proc/}" 2>/dev/null || : ;; esac
done

board() { evidence cli --json work --project "$repository" --limit 0 --fresh; }
board >/dev/null
evidence cli work pin try/pinned landed --project "$repository" >/dev/null

# A program nobody told cagents about.
(cd "$trees/process" && exec setsid sleep 3000 </dev/null >/dev/null 2>&1) &
elsewhere=$!
trap 'kill "$elsewhere" 2>/dev/null || :' EXIT

saved() {
    local _
    for _ in $(seq "$2"); do
        grep -qsx "delete_finished_worktrees = $1" "$fx"/config/cagents-development*/settings.toml && return
        sleep 1
    done
    return 1
}
find_setting() {
    local search
    evidence drive key ctrl+comma >/dev/null
    evidence drive wait 'Interface size' --timeout 15 >/dev/null
    # OCR splits the search field's placeholder unpredictably.
    search=$(evidence drive --json observe | /usr/bin/python3 -I -c '
import json, sys
field = min((r for r in json.load(sys.stdin)["runs"] if "earch" in r["text"] or r["text"].strip() == "settings"),
            key=lambda r: r["y"])
print("{},{}".format(round(field["x"] + field["width"] / 2), round(field["y"] + field["height"] / 2)))')
    evidence drive click "$search" >/dev/null
    evidence drive type 'Delete finished' >/dev/null
}
# setting true|false: as a person sets it, in the window.
setting() {
    if evidence drive wait 'Delete finished worktrees' --timeout 10 >/dev/null &&
        evidence drive click 'Delete finished worktrees' >/dev/null && saved "$1" 10; then
        note "set to $1 in the window"
    else
        note "NOT DRIVEN: the window didn't set it to $1, so settings.toml was edited"
        for file in "$fx"/config/cagents-development*/; do
            file+=settings.toml
            touch "$file"
            sed -i '/^delete_finished_worktrees = /d' "$file"
            sed -i "1i delete_finished_worktrees = $1" "$file"
            # sed has no first line to insert before in an empty file.
            [ -s "$file" ] || echo "delete_finished_worktrees = $1" >"$file"
        done
        saved "$1" 1
    fi
    evidence drive hover 1,1 >/dev/null || :
    evidence shot "finished-worktrees-$1" >/dev/null || note "no shot of the setting at $1"
}
find_setting || note 'the settings search could not be driven'
setting true

# The session's daemon again, a day later. Git and everything else it starts
# stay in the present, as do the times of files.
cc -shared -fPIC -O1 -o "$CAGENTS_EVIDENCE_TASK/later-clock.so" "$here/later-clock.c"
: >"$log"
daemon=$(/usr/bin/python3 -I "$here/lib/replace-daemon.py" "$CAGENTS_EVIDENCE_TASK/rt" "$CAGENTS_EVIDENCE_TASK/later-clock.so" \
    "$log" "FIXTURE_LATER_SECONDS=$later" CAGENTS_LOCAL_DEBUG=1 "CAGENTS_DEVELOPMENT_DAEMON_LOG=$log" \
    'RUST_LOG=cagents_host::host::work::finished=info,cagentsd=info,warn')
daemon=${daemon#daemon }
started=$SECONDS
note "daemon $daemon is $((later / 3600)) hours ahead"
touch -d "@$(($(date +%s) + later))" "$trees/today/README.md"

terminal=$(evidence cli --json terminal spawn --cwd "$trees/terminal" -- sh |
    /usr/bin/python3 -I -c 'import json, sys; print(json.load(sys.stdin)["data"]["terminal"]["session"]["id"])')
evidence cli channel move "$terminal" --new 'A shell' --project "$repository" >/dev/null

# Pull requests are read in the background.
for _ in $(seq 12); do
    board >"$out/board.json"
    judge board <"$out/board.json" >"$out/board.txt" && break
    sleep 5
done
note "$(cat "$out/board.txt")"
judge record "$out/before"

note 'waiting for the first look, ten minutes after the daemon started'
sleep $((started + 590 - SECONDS))
until judge seen "$log" "$out/board.json" || [ "$SECONDS" -ge $((started + 900)) ]; do sleep 5; done
# Longer than it rests between two, for one it should not have come to.
sleep 45
judge record "$out/after"
status=0
judge report "$log" "$out/board.json" "$out/before" "$out/after" | tee "$out/report.txt" || status=1
kill -0 "$daemon" 2>/dev/null || { note 'the later daemon ended, so this proves nothing'; status=1; }

if [ "$SECONDS" -gt 960 ]; then
    note 'no time left to try it switched off'
    exit "$status"
fi
setting false
finished after-off
publish
for _ in $(seq 6); do
    board >"$out/board-off.json"
    if judge finished after-off <"$out/board-off.json"; then ready=1; break; fi
    sleep 5
done
note 'switched off; waiting out another look'
sleep 640
if [ -z "${ready:-}" ]; then
    note 'after-off: the board never called it finished, so this proves nothing'
    status=1
elif [ ! -e "$trees/after-off/notes/after-off.md" ] || grep -q 'path=[^ ]*/after-off\b' "$log"; then
    note 'after-off: expected to stay unread while switched off, and it did not'
    status=1
else
    note 'after-off: stays, as expected while switched off'
fi
kill -0 "$daemon" 2>/dev/null || { note 'the later daemon ended meanwhile'; status=1; }
exit "$status"
