#!/bin/bash
# Several computers for one phone, for evidence of the Android app (mobile/)
# with more than one paired: "workstation", "laptop" and "home-server", each
# a scripts/mobile-pair-fixture with a daemon, projects and agents of its
# own. No desktop session is needed.
#
#   tests/fixtures/mobile-computers-scene.sh start CAGENTS_BIN_DIR [LIMIT]
#   tests/fixtures/mobile-computers-scene.sh on NAME ARGS...   # mobile-pair-fixture ARGS on one
#   tests/fixtures/mobile-computers-scene.sh stop
#
# workstation has laptop and home-server saved as devices, which it reaches
# over SSH, so a phone paired with it can be let in on them too: "Also let it
# reach" in the desktop's pairing question, or `cagents mobile introduce`
# from there. This needs a development build, which reads the network a
# fixture gives it.
#
# workstation and laptop share a project, "journal", and have branches and
# pull requests in progress, which an offline GitHub answers for.
#
# To pair one: `on NAME code`, open the code in the emulator, then
# `on NAME allow`. `on NAME pause` and `resume` take one off the network and
# back. They live under $CAGENTS_COMPUTERS (default
# /var/tmp/cagents-computers-$USER).
set -euo pipefail
here=$(cd -- "$(dirname -- "$0")/../.." && pwd)
. "$here/tests/fixtures/lib/fixture-home.sh"
root=${CAGENTS_COMPUTERS:-/var/tmp/cagents-computers-$USER}
names=(workstation laptop home-server)
seeding=()

on() {
    CAGENTS_PAIR_FIXTURE=$root/$1 "$here/scripts/mobile-pair-fixture" "${@:2}"
}

# project COMPUTER NAME: a repository there.
project() {
    local path=$root/$1/home/$2
    [ -d "$path/.git" ] || GIT_CONFIG_GLOBAL=/dev/null git init --quiet --initial-branch=main "$path"
    GIT_CONFIG_GLOBAL=/dev/null git -C "$path" -c user.name=Fixture -c user.email=fixture@example.invalid \
        commit --quiet --allow-empty --message 'Fixture project'
}

# agent COMPUTER PROJECT CHANNEL PROMPT [BRANCH]: a chat that plays the frames
# on stdin, working in the worktree of BRANCH when given one.
agent() {
    local frames=$root/$1/home/.claude/fixture-frames.jsonl channel
    cat >"$frames"
    local -a at=()
    [ -z "${5:-}" ] || at=(--directory "$root/$1/home/$2/.worktrees/${5//\//-}")
    channel=$(on "$1" cli --json channel spawn --repository "$root/$1/home/$2" --title "$3" | jq -er '.data.channel.id')
    on "$1" cli --json agent spawn --provider claude --model haiku --surface chat \
        --repository "$root/$1/home/$2" --channel "$channel" "${at[@]}" --prompt "$4" >/dev/null
    # Its first turn has opened the frames by then.
    sleep 4
    rm -f -- "$frames"
}

approval() {
    jq -cn --arg text "$1" --arg command "$2" --arg why "$3" '
        {type: "assistant", uuid: "c-@TURN@", message: {id: "c-@TURN@", role: "assistant", content: [{type: "text", text: $text}]}},
        {type: "control_request", request_id: "c-permission-@TURN@", request: {subtype: "can_use_tool", tool_name: "Bash",
            tool_use_id: "c-tool-@TURN@", input: {command: $command, description: $why}}},
        {_sleep: 3600}'
}
finished() {
    jq -cn --arg text "$1" '
        {type: "assistant", uuid: "c-@TURN@", message: {id: "c-@TURN@", role: "assistant", content: [{type: "text", text: $text}]}},
        {type: "result", uuid: "c-@TURN@-r", subtype: "success", is_error: false, result: $text},
        {_end: true}'
}
working() {
    jq -cn --arg text "$1" '
        {type: "assistant", uuid: "c-@TURN@", message: {id: "c-@TURN@", role: "assistant", content: [{type: "text", text: $text}]}},
        {_sleep: 3600}'
}

# branch COMPUTER PROJECT BRANCH SUBJECT: one with a commit of its own, in a worktree.
branch() {
    local path=$root/$1/home/$2 tree=$root/$1/home/$2/.worktrees/${3//\//-}
    [ ! -e "$tree" ] || return 0
    printf '.worktrees/\n' >"$path/.git/info/exclude"
    GIT_CONFIG_GLOBAL=/dev/null git -C "$path" worktree add --quiet -b "$3" "$tree" main
    printf '%s\n' "$4" >"$tree/${3//\//-}.md"
    git -C "$tree" add --all
    GIT_CONFIG_GLOBAL=/dev/null git -C "$tree" -c user.name=Fixture -c user.email=fixture@example.invalid commit --quiet --message "$4"
}

# forge COMPUTER PROJECT...: gives it an offline GitHub, where these projects are.
forge() {
    local home=$root/$1/home each
    install -m 755 "$here/tests/fixtures/fixture-gh.sh" "$root/$1/bin/gh"
    mkdir -p "$home/.config"
    : >"$home/.config/fixture-forge"
    for each in "${@:2}"; do
        git -C "$home/$each" remote add origin "https://github.com/fixture/$each" 2>/dev/null || true
        git -C "$home/$each" update-ref refs/remotes/origin/main main
        git -C "$home/$each" symbolic-ref refs/remotes/origin/HEAD refs/remotes/origin/main
    done
    jq -n --arg now "$(date -u +%FT%TZ)" '
        def pr($repo; $number; $title; $head; $more):
            {id: "PR_\($repo)\($number)", headRefOid: ("1" * 40), baseRefOid: ("0" * 40), number: $number, url: "https://github.com/fixture/\($repo)/pull/\($number)", title: $title, state: "OPEN", isDraft: false,
             headRefName: $head, baseRefName: "main", createdAt: $now, updatedAt: $now, mergeStateStatus: "CLEAN", reviewDecision: "", labels: [], statusCheckRollup: [], author: {login: "fixture"}, body: $title,
             additions: 48, deletions: 12, changedFiles: 3, mergeable: "MERGEABLE",
             headRepositoryOwner: {login: "fixture"}, headRepository: {name: $repo}} + $more;
        def check($name; $conclusion):
            {__typename: "CheckRun", name: $name, workflowName: "CI", status: "COMPLETED", conclusion: $conclusion,
             startedAt: $now, completedAt: $now, detailsUrl: "https://github.com/fixture/ci/actions/runs/1"};
        [pr("journal"; 31; "Keep the last row of a Markdown export"; "fix/markdown-export"; {body: "An export to Markdown ends with the last entry again; it stopped one page early. Exports made before can be made anew.\n\n## Tested\n\nExported a journal of 1, 50 and 51 entries.", fixtureReviewFiles: [{path: "fix-markdown-export.md", changeType: "ADDED", additions: 1, deletions: 0, viewerViewedState: "UNVIEWED"}], reviewDecision: "APPROVED", statusCheckRollup: [check("tests"; "SUCCESS")]}),
         pr("journal"; 28; "Search entries by tag"; "feat/tag-search"; {body: "Typing # in the search lists tags and narrows entries to one. The order of the list stays as it was.", statusCheckRollup: [check("tests"; "FAILURE")]}),
         pr("billing-service"; 104; "Round invoices once, at the total"; "fix/invoice-rounding"; {isDraft: true, body: "Totals agree with the tax export to the cent. Lines still show their own rounded amounts."}),
         pr("billing-service"; 107; "Show the due date on every invoice"; "feat/due-date"; {body: "People see when an invoice is due without opening it. Overdue ones say by how many days.", mergeable: "CONFLICTING", mergeStateStatus: "DIRTY", statusCheckRollup: [check("tests"; "SUCCESS")]}),
         pr("ferry"; 12; "Resume a ferry after a crash"; "fix/crash-on-resume"; {body: "The app opens where it was instead of closing when the phone had put it away. Unsent notes are kept.", reviewDecision: "REVIEW_REQUIRED", statusCheckRollup: [check("tests"; "SUCCESS")]})]' \
        >"$home/.config/fixture-forge-prs.json"
}

seed_workstation() {
    project workstation billing-service
    project workstation journal
    forge workstation billing-service journal
    branch workstation journal fix/markdown-export 'Keep the last row of a Markdown export'
    branch workstation billing-service fix/invoice-rounding 'Round invoices once, at the total'
    branch workstation billing-service feat/due-date 'Show the due date on every invoice'
    branch workstation billing-service spike/tax-tables 'Try yearly tax tables'
    finished 'Fixed: the loop stopped one page early. The export tests pass.' |
        agent workstation journal 'Markdown export' 'Fix the Markdown export dropping its last row' fix/markdown-export
    finished 'Every invoice shows its due date now, and overdue ones by how many days.' |
        agent workstation billing-service 'Due dates' 'Show when each invoice is due' feat/due-date
    working 'Rounding once at the total, then I will run the tax export.' |
        agent workstation billing-service 'Invoice rounding' 'Fix the invoice rounding drift' fix/invoice-rounding
    approval 'The test keys rotated, so I will replay the failed deliveries.' './scripts/replay-webhooks --status failed' 'Replay the failed deliveries' |
        agent workstation billing-service 'Stripe webhooks' 'Replay the Stripe webhooks that failed overnight'
}
seed_laptop() {
    project laptop ferry
    project laptop journal
    forge laptop ferry journal
    branch laptop journal feat/tag-search 'Search entries by tag'
    branch laptop journal draft/reading-streaks 'Count reading streaks'
    finished 'Tags match by prefix now, and the list keeps its order.' |
        agent laptop journal 'Tag search' 'Search journal entries by tag' feat/tag-search
    jq -cn '
        {type: "control_request", request_id: "c-question-@TURN@", request: {subtype: "can_use_tool", tool_name: "AskUserQuestion",
            tool_use_id: "c-question-tool-@TURN@", input: {questions: [{question: "Which crash report should I start with?", header: "Report",
            multiSelect: false, options: [{label: "Newest"}, {label: "Most frequent"}]}]}}},
        {_sleep: 3600}' | agent laptop ferry 'Crash on resume' 'Find why the app crashes when resuming'
}
seed_home-server() {
    project home-server backups
    jq -cn '{type: "result", uuid: "c-failed-@TURN@", subtype: "error_during_execution", is_error: true, errors: ["The disk filled up during the backup."]}, {_end: true}' |
        agent home-server backups 'Nightly backup' 'Run the nightly backup'
    approval 'The old snapshots can go once the new one is checked.' 'restic forget --keep-daily 7 --prune' 'Prune the old snapshots' |
        agent home-server backups 'Prune snapshots' 'Prune the old snapshots'
}

# network COMPUTER: what it tells of how a phone reaches it, which is the
# emulator's address for this machine instead of the machine's own.
network() {
    local base=$root/$1
    : >"$base/.native-evidence"
    jq -n --arg name "$1" --argjson port "$(port "$1")" \
        --arg key "$(ssh-keygen -lf "$base/host_key.pub" | cut -d' ' -f2)" \
        '{name: $name, port: $port, host_key: $key, lan: ["10.0.2.2"], connections: []}' \
        >"$base/home/.cagents-fixture-mobile-host"
}
port() { sed -n 's/^port=//p' "$root/$1/state"; }

# saves COMPUTER DEVICE...: these are its devices, reached with a key of its own.
saves() {
    local base=$root/$1 bin device data
    bin=$(sed -n 's/^bin=//p' "$base/state")
    [ -e "$base/device_key" ] || ssh-keygen -q -t ed25519 -N '' -C fixture-devices -f "$base/device_key"
    printf '#!/bin/sh\nexec /usr/bin/ssh -F %s "$@"\n' "$base/ssh_config" >"$base/bin/ssh"
    chmod 755 "$base/bin/ssh"
    : >"$base/ssh_config"
    : >"$base/known_hosts"
    for device in "${@:2}"; do
        printf 'Host %s\n  HostName 127.0.0.1\n  HostKeyAlias %s\n  Port %s\n  IdentityFile %s\n  IdentitiesOnly yes\n  UserKnownHostsFile %s\n' \
            "$device" "$device" "$(port "$device")" "$base/device_key" "$base/known_hosts" >>"$base/ssh_config"
        printf '%s %s\n' "$device" "$(cut -d' ' -f1,2 "$root/$device/host_key.pub")" >>"$base/known_hosts"
        cat "$base/device_key.pub" >>"$root/$device/authorized_keys"
        data=$(compgen -G "$root/$device/home/.local/share/cagents*/device-id" | head -1)
        jq -n --arg name "$device" --arg executable "$bin/cagents" --arg id "$(cat "$data")" \
            '{name: $name, host: $name, executable: $executable, device_id: $id}'
    done | jq -s '{devices: .}' >"$base/devices.json"
    data=$(compgen -G "$base/home/.config/cagents*" | head -1)
    install -m 600 "$base/devices.json" "$data/devices.json"
}

case ${1:-} in
start)
    [ $# -ge 2 ] || { echo "start needs CAGENTS_BIN_DIR" >&2; exit 2; }
    mkdir -p "$root"
    chmod 700 "$root"
    for name in "${names[@]}"; do
        on "$name" start "$2" --name "$name" --limit "${3:-7200}"
        # Seeding writes there, and only the fixture's own home may take that.
        require_fixture_home CLAUDE_CONFIG_DIR "$root/$name/home/.claude"
        "seed_$name" &
        seeding+=("$!")
    done
    for pid in "${seeding[@]}"; do wait "$pid"; done
    for name in "${names[@]}"; do network "$name"; done
    saves workstation laptop home-server
    ;;
on) shift; on "$@" ;;
stop)
    for name in "${names[@]}"; do [ ! -e "$root/$name" ] || on "$name" stop; done
    rmdir "$root" 2>/dev/null || true
    ;;
*) echo "usage: see the comment at the top of $0" >&2; exit 2 ;;
esac
