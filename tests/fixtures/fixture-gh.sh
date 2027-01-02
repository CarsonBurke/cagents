#!/bin/sh
# Offline GitHub CLI for native-evidence fixtures, installed as the fixture's
# `gh`. Without the switch it refuses everything, so no forge state appears.
# With $FIXTURE/home/.config/fixture-forge present it answers as a gh signed in
# to github.com whose repositories have only the seeded pull requests below,
# using the output shapes the app's parsers in crates/cagents-repository/src/github.rs expect from the
# real CLI. `gh pr create` adds to those seeds. Nothing here reaches the
# network.
#
# Optional, with the switch on:
#   home/.config/fixture-forge-prs.json  An array of pull requests in the shape
#       `gh pr list --json` prints, each with at least number, url, title,
#       state, headRefName, baseRefName, updatedAt, headRepositoryOwner and
#       headRepository. Each repository lists
#       those whose url is under https://github.com/OWNER/NAME/pull/, in file
#       order. An optional fixtureReviewRequests counts the times the viewer
#       was asked to review it. A fixtureReviewFiles array enables that PR's
#       review context, file, discussion and checkout reads, and marking its
#       files viewed or not, which rewrites their viewerViewedState here.
#       It is ready to merge as its mergeStateStatus says (CLEAN unless given),
#       by an account with fixtureViewerPermission (WRITE unless given), in the
#       ways fixtureMergeMethods lists (["SQUASH"] unless given), the first of
#       which GitHub offers. Merging it rewrites its state here.
#       fixtureMergeMessage, {title, body}, is what GitHub proposes for the
#       merge's commit, and becomes what the merge asked for.
#       fixtureHeadBranchDeleted says its branch is gone, as after a merge.
#       fixtureReviewThreads supplies the review threads, when present. A
#       comment is the viewer's when its author is `fixture`, and published
#       unless its commentState is PENDING.
#       fixtureReviews, each {id, url, state, author: {login}, commit: {oid},
#       body}, are its reviews, oldest first. Those that can hold it back
#       are COMMENTED ones, and each author's last of the others. They are by
#       someone who can push unless authorCanPushToRepository is false.
#       The viewer's review writes change these two here: starting, submitting
#       and discarding a pending review, posting, answering, editing and
#       deleting its comments or published ones, and resolving a thread. Each
#       is a line of home/.config/fixture-review-writes.tsv: when, what, and
#       what it said, or `refused` or `limited` before what GitHub didn't do.
#       fixtureComments are the comments on the pull request itself, in the
#       shape of the review query's nodes. Posting one adds it here.
#       fixtureTimeline are other nodes of its timeline, in the shape of the
#       activity query's, which the comments and reviews join by when they
#       were made. fixtureAssignees and fixtureRequested are logins, and
#       fixtureUnlistedChecks counts checks past the ones GitHub listed.
#       fixtureCommits lists its commits' IDs, oldest first, or else it has
#       only its head.
#   home/.config/fixture-forge-base-checks.json  An array of checks in the
#       shape of a seed's statusCheckRollup, which the last commit of every
#       base branch has. Without it, that commit has none.
#   home/.config/fixture-forge-issues.json  An array of issues, each with
#       number, url (https://github.com/OWNER/NAME/issues/N), title, state
#       (OPEN or CLOSED) and updatedAt, and optionally stateReason
#       (COMPLETED, NOT_PLANNED or DUPLICATE), author.login and body. A lookup by
#       number answers a number no pull request is seeded with as its issue.
#       fixtureClosedBy says what closed a CLOSED one: the number of a seeded
#       pull request or a commit's SHA; without it, a person did. An open seed
#       into main whose body says `Closes #N` would close issue N, and merging
#       it here does. Issues are listed, searched, read, commented on, closed
#       and reopened too: id names one in a change, or else I_fixtureN; labels,
#       fixtureAssignees, fixtureComments and fixtureTimeline are as a pull
#       request's, and fixtureLocked locks it. fixture-forge-activity-error
#       and fixture-forge-comment-error refuse for issues as well.
#   home/.config/fixture-forge-job-logs/JOB.log  The whole log of the Actions
#       job JOB, each line after the time it was printed, as GitHub keeps it.
#       Without it, GitHub has none (404).
#   home/.config/fixture-forge-job-logs/JOB.json  The job itself, as GitHub's
#       REST API answers it: `steps`, each with name, conclusion, started_at
#       and completed_at. Without it, no step is known to have failed (404).
#   home/.config/fixture-forge-rerun-error  GitHub's words as it refuses to run
#       failed jobs again. Without it, the failed checks whose detailsUrl names
#       the run are in progress from then on, as jobs with new numbers.
#   home/.config/fixture-forge-canonical-repository  The canonical OWNER/NAME
#       to return for case-insensitive matches in repo view.
#   home/.config/fixture-forge-delay  Seconds every answer waits first.
#   home/.config/fixture-forge-graphql-reset  A Unix timestamp. GraphQL
#       fails with exhausted primary quota until then; REST still answers.
#   home/.config/fixture-review-limit-after  Seconds: the next comment added to
#       a pending review is taken, and spends GraphQL's quota for that long.
#   home/.config/fixture-forge-listing-error  What gh says on stderr as the
#       Work board's authored listing fails; every other read still answers.
#   home/.config/fixture-forge-browser-first-page-error  What gh says on
#       stderr when the PR browser reads its first open or search page.
#       Reads with a cursor still succeed.
#   home/.config/fixture-forge-daemon-error  What gh says on stderr as every
#       read by the daemon fails; the windows' reads still answer.
#   home/.config/fixture-forge-discussion-error  What gh says on stderr
#       when loading discussion, while the review context and files still load.
#   home/.config/fixture-forge-activity-error  What gh says on stderr when
#       loading a pull request's checks and conversation.
#   home/.config/fixture-forge-comment-error  GitHub's words as it refuses a
#       comment on a pull request.
#   home/.config/fixture-forge-viewed-error  GitHub's words as it refuses to
#       mark any file viewed or not viewed.
#   home/.config/fixture-forge-comment-lost  The connection breaks as a comment
#       on a pull request is sent, and GitHub doesn't get it.
#   home/.config/fixture-forge-create-lost  The connection breaks as a pull
#       request is created. With the word "made", GitHub got it first; with
#       "unread", its branch's pull requests can't be read afterwards.
#   avatars/OWNER.image  Copied into the app's avatar cache, with a fresh
#       modification time, whenever the app resolves a repository. Any PNG,
#       JPEG, GIF or WebP up to 1 MiB and 1024x1024 pixels.
set -eu
. "$(dirname -- "$(readlink -f -- "$0")")/lib/fixture-home.sh"
require_fixture_home HOME

# Installed as $FIXTURE/bin/gh. Its own location is the root: gh runs from
# the app and from the daemon, and neither promises to pass the fixture's
# CAGENTS_EVIDENCE_FIXTURE on to what it starts.
fixture=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
config=$fixture/home/.config
require_fixture_home XDG_CONFIG_HOME "$config"
require_fixture_home HOME "$fixture/home"
require_fixture_home XDG_CACHE_HOME "${XDG_CACHE_HOME:-$HOME/.cache}"
if [ ! -e "$config/fixture-forge" ]; then
    printf '%s\n' 'gh: the fixture has no forge access' >&2
    exit 1
fi

# Opt-in slow GitHub: home/.config/fixture-forge-delay holds the seconds,
# such as 3 or 0.5, that every answer waits, so a step can capture what the
# app shows while GitHub is still answering. Read on every call.
delay_file=$config/fixture-forge-delay
if [ -e "$delay_file" ]; then
    delay=$(head -n 1 -- "$delay_file" 2>/dev/null || :)
    if ! printf '%s\n' "$delay" | grep -Eqx '([0-9]+(\.[0-9]*)?|\.[0-9]+)'; then
        printf 'gh: %s must hold a number of seconds, such as 3 or 0.5, not "%s"\n' "$delay_file" "$delay" >&2
        exit 1
    fi
    sleep "$delay"
fi

daemon_error=$config/fixture-forge-daemon-error
reader=$(readlink -- "/proc/$PPID/exe" 2>/dev/null || :)
# A rebuilt executable's running process reads as deleted.
reader=${reader% (deleted)}
if [ -f "$daemon_error" ] && [ "${reader##*/}" = cagentsd ]; then
    cat -- "$daemon_error" >&2
    exit 1
fi

login=fixture
viewer_id=U_kgDOFixture
# The issues of its repository that a pull request closes by merging, by the
# closing keywords in its body. Every fixture repository's default branch is
# main, and a pull request into another branch closes none.
closes_jq='
    def closes:
        if .baseRefName != "main" then [] else
            [(.body // "") | scan("(?i)(?:^|[^\\w-])(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?):?[ \\t]+#([0-9]+)\\b")
             | .[0] | tonumber] | unique end;'
# GitHub's state of a check rollup, over every check in it, and a seeded
# rollup's checks in GraphQL's shape, a hundred per page from offset $from.
checks_jq='
    def aggregate:
        map((.conclusion // .state // .status // "UNKNOWN") | ascii_upcase) as $states
        | if any($states[]; IN("FAILURE", "ERROR", "CANCELLED", "TIMED_OUT", "ACTION_REQUIRED", "STARTUP_FAILURE", "STALE")) then "FAILURE"
          elif any($states[]; IN("PENDING", "QUEUED", "IN_PROGRESS", "REQUESTED", "WAITING", "EXPECTED")) then "PENDING"
          elif all($states[]; IN("SUCCESS", "NEUTRAL", "SKIPPED")) then "SUCCESS"
          else "ERROR" end;
    def merge_state:
        .mergeStateStatus // (if (.statusCheckRollup // [] | length > 0 and aggregate != "SUCCESS")
            then "UNSTABLE" else "CLEAN" end);
    def counts_by_state(kind):
        map(select(.__typename == kind)
            | if kind == "CheckRun" and .status == "COMPLETED" then .conclusion // .status
              else .status // .state end)
        | group_by(.) | map({state: .[0], count: length});
    def counted:
        {totalCount: length,
         checkRunCountsByState: counts_by_state("CheckRun"),
         statusContextCountsByState: counts_by_state("StatusContext")};
    def contexts($from):
        {totalCount: length,
         pageInfo: {hasNextPage: (length > $from + 100),
             endCursor: (if length > $from + 100 then ($from + 100 | tostring) else null end)},
         nodes: (.[$from:$from + 100] | map(
            if .__typename == "CheckRun"
            then del(.workflowName, .event) + {checkSuite: (if .workflowName
                then {workflowRun: ({workflow: {name: .workflowName}}
                    + (if .event then {event} else {} end))} else null end)}
            else . end))};
    # An authored pull request as the Work board lists it, and what it asks
    # beyond that of an open one, its checks as `checks` puts them.
    def authored: {number, title, state, isDraft, headRefName, headRefOid,
        headRepository, headRepositoryOwner, baseRefName, createdAt, updatedAt, mergedAt, closedAt,
        url, additions, deletions, changedFiles};
    def authored_state(checks): {mergeable, mergeStateStatus: merge_state, reviewDecision,
        commits: {nodes: [{commit: {statusCheckRollup:
            (if (.statusCheckRollup // [] | length) == 0 then null
             else .statusCheckRollup | {state: aggregate, contexts: checks} end)}}]}};'
browser_jq="$checks_jq"'
    def browser_row:
        with_entries(select(.key | startswith("fixture") | not))
        | .headRepository.owner = .headRepositoryOwner
        | .commits = {nodes: [{commit: {statusCheckRollup:
            (if (.statusCheckRollup // [] | length) == 0 then null
             else {state: (.statusCheckRollup | aggregate)} end)}}]}
        | del(.statusCheckRollup);
    def pull_request_page($from; row):
        {nodes: (.[$from:$from + 50] | map(row)),
         pageInfo: {hasNextPage: (length > $from + 50),
             endCursor: (if length > $from + 50 then ($from + 50 | tostring) else null end)}};'
# A review comment as the viewer sees it, and a thread of them.
threads_jq='
    def seen: (.author.login == $login) as $own
        | {viewerDidAuthor: $own, viewerCanUpdate: $own, viewerCanDelete: $own, commentState: "SUBMITTED"} + .;
    def seen_thread: .comments.nodes |= map(seen);'
# A seeded issue as a list shows it, and its node ID.
issue_jq='
    def issue_id: .id // "I_fixture\(.number)";
    def issue_row: {number, title, url, state, createdAt: (.createdAt // .updatedAt), updatedAt, author: (.author // {login: "octocat"}),
        stateReason: (.stateReason // (if .state == "CLOSED" then "COMPLETED" else null end)),
        labels: {nodes: (.labels // [])}, comments: {totalCount: (.fixtureComments // [] | length)}};'
# Ends each of a request's fields where they are kept together.
separator=$(printf '\036')
pull_requests=$config/fixture-forge-prs.json
issues=$config/fixture-forge-issues.json

# Opt-in native polling evidence. Record operation labels, never query bodies.
trace() {
    [ -e "$config/fixture-forge-trace" ] || return 0
    printf '%s\t%s\t%s\n' "$(date +%s)" "$PPID" "$1" >> "$config/fixture-forge-requests.tsv"
}

# A line about a review write: tab-separated words.
log_review_write() {
    printf '%s\t%s\n' "$(date +%s)" "$1" >> "$config/fixture-review-writes.tsv"
}

# gh's refusal of a value flag given last, with no value.
need() {
    [ "$1" -ge 2 ] || {
        printf 'flag needs an argument: %s\n' "$2" >&2
        exit 1
    }
}

require_browser_first_page() {
    browser_error=$config/fixture-forge-browser-first-page-error
    if [ -z "$cursor" ] && [ -f "$browser_error" ]; then
        cat -- "$browser_error" >&2
        exit 1
    fi
}

unsupported() {
    printf 'gh: the fixture forge does not support `gh %s`; it only answers what the app reads\n' "$*" >&2
    exit 1
}

# gh --include prints the status line, then headers ending in CRLF.
headers() {
    status=$1 resource=$2 remaining=${3:-4999} reset=${4:-$(($(date +%s) + 3600))}
    printf 'HTTP/2.0 %s\n' "$status"
    printf '%s\r\n' \
        "Date: $(LC_ALL=C date -u '+%a, %d %b %Y %H:%M:%S GMT')" \
        'Content-Type: application/json; charset=utf-8' \
        'X-Github-Media-Type: github.v3; format=json' \
        'X-Ratelimit-Limit: 5000' \
        "X-Ratelimit-Remaining: $remaining" \
        "X-Ratelimit-Reset: $reset" \
        "X-Ratelimit-Resource: $resource" \
        "X-Ratelimit-Used: $((5000 - remaining))" \
        ''
}

# gh api --include returns HTTP headers on stdout. For GraphQL reads made
# through porcelain, the fixture exposes the response headers on stderr.
require_graphql_quota() {
    reset_file=$config/fixture-forge-graphql-reset
    [ -f "$reset_file" ] || return 0
    reset=$(cat -- "$reset_file")
    case $reset in
        '' | *[!0-9]*)
            printf 'gh: %s must hold a Unix reset timestamp\n' "$reset_file" >&2
            exit 1
            ;;
    esac
    [ "$reset" -gt "$(date +%s)" ] || return 0
    case ${mutation:-} in *Review*) log_review_write "limited	$mutation" ;; esac
    if "${1:-false}"; then
        headers '200 OK' graphql 0 "$reset"
        printf '%s\n' '{"errors":[{"type":"RATE_LIMITED","message":"API rate limit already exceeded"}]}'
    else
        headers '200 OK' graphql 0 "$reset" >&2
    fi
    printf '%s\n' 'GraphQL: API rate limit already exceeded' >&2
    exit 1
}

# OWNER/NAME of a github.com remote URL, or nothing for any other host.
github_slug() {
    url=${1%/}
    url=${url%.git}
    printf '%s\n' "$url" | sed -nE \
        's#^(https?://([^@/]*@)?|ssh://([^@/]*@)?|git://|[^@/:]+@)?(www\.)?[Gg][Ii][Tt][Hh][Uu][Bb]\.[Cc][Oo][Mm](:[0-9]+)?[:/]([A-Za-z0-9-]+)/([A-Za-z0-9._-]+)$#\6/\7#p'
}

repository_json() {
    canonical_file=$config/fixture-forge-canonical-repository
    if [ -f "$canonical_file" ]; then
        canonical=$(cat -- "$canonical_file")
        if [ -n "$canonical" ] && [ "$(github_slug "https://github.com/$canonical")" = "$canonical" ] &&
            [ "$(printf '%s' "$canonical" | tr '[:upper:]' '[:lower:]')" = "$(printf '%s' "$1" | tr '[:upper:]' '[:lower:]')" ]; then
            set -- "$canonical"
        fi
    fi
    printf '{"nameWithOwner":"%s","url":"https://github.com/%s"}\n' "$1" "$1"
}

# The app's cache directory is its storage name, lower-cased by the
# directories crate; it accepts a cached image younger than seven days.
seed_avatars() {
    [ -d "$fixture/avatars" ] || return 0
    storage=$(printf 'cagents-development%s' "${CAGENTS_DEVELOPMENT_INSTANCE:+-$CAGENTS_DEVELOPMENT_INSTANCE}" |
        tr '[:upper:]' '[:lower:]')
    cache=${XDG_CACHE_HOME:-${HOME:-}/.cache}/$storage/github-avatars
    for image in "$fixture"/avatars/*.image; do
        [ -f "$image" ] || continue
        owner=$(basename -- "$image" .image | tr '[:upper:]' '[:lower:]')
        cached=$cache/github.com-$owner.image
        # A seed that can't be written leaves the app without that avatar,
        # as a failed download would; it never fails the repository's read.
        mkdir -p -- "$cache" 2>/dev/null || return 0
        if cmp -s -- "$image" "$cached"; then
            touch -- "$cached" 2>/dev/null || :
        else
            # Published whole: the app may be reading the previous copy.
            cp -- "$image" "$cached.$$" 2>/dev/null &&
                mv -f -- "$cached.$$" "$cached" 2>/dev/null ||
                rm -f -- "$cached.$$"
        fi
    done
}

# gh's own order for choosing a repository among a checkout's remotes.
repo_view() {
    slug=
    while [ "$#" -gt 0 ]; do
        case $1 in
            --json | -q | --jq | -t | --template | -b | --branch) need "$#" "$1"; shift ;;
            --json=* | --jq=* | --template=* | --branch=* | -w | --web) ;;
            -*) ;;
            *) slug=$1 ;;
        esac
        shift
    done
    seed_avatars
    if [ -n "$slug" ]; then
        repository_json "${slug#github.com/}"
        return
    fi
    if ! git rev-parse --git-dir >/dev/null 2>&1; then
        printf '%s\n' 'failed to run git: fatal: not a git repository (or any of the parent directories): .git' >&2
        exit 1
    fi
    remotes=$(git remote)
    if [ -z "$remotes" ]; then
        printf '%s\n' 'no git remotes found' >&2
        exit 1
    fi
    # As gh does, the remote `gh repo set-default` marked comes first, then
    # upstream, github, origin and the rest.
    resolved=$(git config --get-regexp '^remote\..*\.gh-resolved$' 2>/dev/null |
        sed -n 's/^remote\.\(.*\)\.gh-resolved base$/\1/p' || :)
    for name in $resolved upstream github origin $(printf '%s\n' "$remotes" | grep -vx -e upstream -e github -e origin || :); do
        printf '%s\n' "$remotes" | grep -qxF -- "$name" || continue
        # Read the configured URL before any offline file transport rewrite.
        slug=$(github_slug "$(git config --get-all "remote.$name.url" | sed -n '1p')")
        if [ -n "$slug" ]; then
            repository_json "$slug"
            return
        fi
    done
    printf '%s\n' 'none of the git remotes configured for this repository point to a known GitHub host. To tell gh about a new GitHub host, please use `gh auth login`' >&2
    exit 1
}

auth_status() {
    host= json=
    while [ "$#" -gt 0 ]; do
        case $1 in
            --hostname | -h) need "$#" "$1"; shift; host=${1:-} ;;
            --hostname=*) host=${1#*=} ;;
            --json) need "$#" "$1"; shift; json=${1:-} ;;
            --json=*) json=${1#*=} ;;
        esac
        shift
    done
    if [ -n "$json" ] && [ "$json" != hosts ]; then
        printf 'Unknown JSON field: "%s"\nAvailable fields:\n  hosts\n' "$json" >&2
        exit 1
    fi
    if [ -n "$host" ] && [ "$(printf '%s' "$host" | tr '[:upper:]' '[:lower:]')" != github.com ]; then
        printf 'You are not logged into any accounts on %s\n' "$host" >&2
        if [ -n "$json" ]; then
            printf '%s\n' '{"hosts":{}}'
            exit 0
        fi
        exit 1
    fi
    if [ -n "$json" ]; then
        printf '{"hosts":{"github.com":[{"state":"success","active":true,"host":"github.com","login":"%s","tokenSource":"keyring","scopes":"gist, read:org, repo, workflow","gitProtocol":"https"}]}}\n' "$login"
    else
        printf '%s\n' 'github.com' \
            "  ✓ Logged in to github.com account $login (keyring)" \
            '  - Active account: true' \
            '  - Git operations protocol: https' \
            '  - Token: gho_************************************' \
            "  - Token scopes: 'gist', 'read:org', 'repo', 'workflow'"
    fi
}

# The seeded pull requests of OWNER/NAME.
seeded() {
    if [ ! -f "$pull_requests" ]; then
        printf '[]\n'
        return
    fi
    jq -c --arg prefix "https://github.com/$1/pull/" '
        map(select(.url | ascii_downcase | startswith($prefix | ascii_downcase)))' "$pull_requests"
}

# Keeps only the requested --json fields, as gh prints them.
select_fields() {
    jq -c --arg fields "$1" '($fields | split(",")) as $keep
        | def pick: with_entries(select(.key as $key | $keep | index($key)));
        if type == "array" then map(pick) else pick end'
}

# A seed the app could not parse fails here, naming the file: in the app it
# would be a failed read, which pauses that host's refreshes. These are the
# fields crates/cagents-repository/src/github.rs's PullRequest requires.
check_seed() {
    [ -f "$pull_requests" ] || return 0
    if ! jq -e 'type == "array" and all(.[]; type == "object"
            and (.number | type) == "number"
            and all(.url, .title, .headRefName, .baseRefName, .updatedAt; type == "string")
            and (.state | IN("OPEN", "CLOSED", "MERGED"))
            and (.headRepositoryOwner.login | type) == "string"
            and (.headRepository.name | type) == "string")' "$pull_requests" >/dev/null 2>&1; then
        printf 'gh: %s must be a JSON array of pull requests, each with a number, url, title, state (OPEN, CLOSED or MERGED), headRefName, baseRefName, updatedAt, headRepositoryOwner.login and headRepository.name\n' "$pull_requests" >&2
        exit 1
    fi
}

# The seeded issues of OWNER/NAME $1, or none.
seeded_issues() {
    if [ ! -f "$issues" ]; then
        printf '[]\n'
        return
    fi
    if ! jq -e 'type == "array" and all(.[]; type == "object"
            and (.number | type) == "number"
            and all(.url, .title, .updatedAt; type == "string")
            and (.state | IN("OPEN", "CLOSED")))' "$issues" >/dev/null 2>&1; then
        printf 'gh: %s must be a JSON array of issues, each with a number, url, title, state (OPEN or CLOSED) and updatedAt\n' "$issues" >&2
        exit 1
    fi
    jq -c --arg prefix "https://github.com/$1/issues/" '
        map(select(.url | ascii_downcase | startswith($prefix | ascii_downcase)))' "$issues"
}

# One issue with its conversation, or only that the number is a pull request's.
issue_read() {
    if [ -f "$config/fixture-forge-activity-error" ]; then
        cat -- "$config/fixture-forge-activity-error" >&2
        exit 1
    fi
    check_seed
    found_issues=$(seeded_issues "$owner/$name")
    found=$(seeded "$owner/$name" | jq -c --argjson number "${number:-0}" --arg login "$login" \
        --argjson issues "$found_issues" "$issue_jq"'
        if any(.[]; .number == $number) then {__typename: "PullRequest"}
        else $issues | map(select(.number == $number)) | first // empty
            | {__typename: "Issue", id: issue_id, body: (.body // ""),
               locked: (.fixtureLocked // false), viewerCanClose: true, viewerCanReopen: true,
               assignees: {nodes: (.fixtureAssignees // [] | map({login: .}))}, milestone: null,
               timelineItems: ([(.fixtureComments // [] | .[] | {__typename: "IssueComment", isMinimized: false} + .),
                    (.fixtureTimeline // [] | .[])] | sort_by(.createdAt)
                    | {nodes: .[-60:], pageInfo: {hasPreviousPage: (length > 60)}})} + issue_row
        end')
    ! "$include" || headers '200 OK' graphql
    if [ -z "$found" ]; then
        message="Could not resolve to an issue or pull request with the number of ${number:-0}."
        jq -nc --arg message "$message" '{data: {repository: {issueOrPullRequest: null}},
            errors: [{type: "NOT_FOUND", path: ["repository", "issueOrPullRequest"], message: $message}]}'
        printf 'gh: %s\n' "$message" >&2
        exit 1
    fi
    printf '%s\n' "$found" | jq -c --arg login "$login" '{data: {viewer: {login: $login},
        repository: {viewerPermission: "WRITE", issueOrPullRequest: .}}}'
}

# closeIssue and reopenIssue on a seeded issue, found by its node ID.
set_issue_state() {
    state=OPEN reason=
    case $query in
        *stateReason:COMPLETED*) state=CLOSED reason=COMPLETED ;;
        *stateReason:NOT_PLANNED*) state=CLOSED reason=NOT_PLANNED ;;
    esac
    ! "$include" || headers '200 OK' graphql
    exec 9>>"$config/fixture-forge-create.lock"
    flock 9
    if ! jq -e --arg id "$node" "$issue_jq"'any(.[]; issue_id == $id)' "$issues" >/dev/null 2>&1; then
        jq -nc --arg field "$mutation" --arg id "$node" '{data: {($field): null}, errors: [{type: "NOT_FOUND",
            path: [$field], message: "Could not resolve to a node with the global id of \($id)"}]}'
        printf 'gh: Could not resolve to a node with the global id of %s\n' "$node" >&2
        exit 1
    fi
    now=$(date -u +%Y-%m-%dT%H:%M:%SZ)
    next=$(mktemp "$issues.XXXXXX")
    jq --arg id "$node" --arg now "$now" --arg login "$login" --arg state "$state" --arg reason "$reason" "$issue_jq"'
        map(if issue_id == $id and .state != $state then
            . + {state: $state, updatedAt: $now, stateReason: (if $reason == "" then null else $reason end)}
            | .fixtureTimeline += [{__typename: (if $state == "OPEN" then "ReopenedEvent" else "ClosedEvent" end),
                actor: {login: $login}, createdAt: $now}
                + (if $state == "OPEN" then {} else {stateReason: $reason} end)]
            else . end)' "$issues" > "$next"
    mv -- "$next" "$issues"
    log_review_write "$mutation	$node	$reason"
    jq -nc --arg field "$mutation" --arg state "$state" '{data: {($field): {issue: {state: $state}}}}'
}

pr_not_found() {
    printf 'GraphQL: Could not resolve to a PullRequest with the number of %s. (repository.pullRequest)\n' "$1" >&2
    exit 1
}

pr() {
    subcommand=${1:-}
    [ "$#" -eq 0 ] || shift
    slug= state=open head= author= limit=30 fields= number= base= title= body_file= draft=false
    while [ "$#" -gt 0 ]; do
        case $1 in
            -R | --repo) need "$#" "$1"; shift; slug=${1#github.com/} ;;
            --repo=*) slug=${1#*=}; slug=${slug#github.com/} ;;
            -s | --state) need "$#" "$1"; shift; state=$1 ;;
            --state=*) state=${1#*=} ;;
            -H | --head) need "$#" "$1"; shift; head=$1 ;;
            --head=*) head=${1#*=} ;;
            -B | --base) need "$#" "$1"; shift; base=$1 ;;
            --base=*) base=${1#*=} ;;
            -t | --title) need "$#" "$1"; shift; title=$1 ;;
            --title=*) title=${1#*=} ;;
            -F | --body-file) need "$#" "$1"; shift; body_file=$1 ;;
            --body-file=*) body_file=${1#*=} ;;
            -d | --draft) draft=true ;;
            -A | --author) need "$#" "$1"; shift; author=$1 ;;
            --author=*) author=${1#*=} ;;
            -L | --limit) need "$#" "$1"; shift; limit=$1 ;;
            --limit=*) limit=${1#*=} ;;
            --json) need "$#" "$1"; shift; fields=$1 ;;
            --json=*) fields=${1#*=} ;;
            -S | --search | -l | --label | -a | --assignee | --app | -q | --jq | -T | --template \
                | -r | --reviewer | -b | --body) need "$#" "$1"; shift ;;
            -*) ;;
            *) number=$1 ;;
        esac
        shift
    done
    if [ -z "$slug" ]; then
        slug=$(repo_view | sed -nE 's#^\{"nameWithOwner":"([^"]+)".*#\1#p')
    fi
    case $subcommand in
        list | view | checks)
            # Without --json gh prints a table for people, which the app never reads.
            [ -n "$fields" ] || unsupported pr "$subcommand" without --json
            ;;
        create) ;;
        *) unsupported pr "$subcommand" ;;
    esac
    check_seed
    case $subcommand in
        list)
            trace "pr list author=$author repository=$slug"
            require_graphql_quota
            case $state in
                open | closed | merged | all) ;;
                *)
                    printf 'invalid argument "%s" for "-s, --state" flag: valid values are {open|closed|merged|all}\n' "$state" >&2
                    exit 1
                    ;;
            esac
            [ "$author" != @me ] || author=$login
            if [ ! -f "$pull_requests" ]; then
                printf '[]\n'
                return
            fi
            seeded "$slug" | jq -c --arg state "$state" --arg head "$head" --arg author "$author" \
                --argjson limit "$limit" '
                map(select(
                    ($state == "all"
                        or ($state == "open" and .state == "OPEN")
                        or ($state == "closed" and (.state == "CLOSED" or .state == "MERGED"))
                        or ($state == "merged" and .state == "MERGED"))
                    and ($head == "" or .headRefName == $head)
                    and ($author == "" or .author.login == $author)))
                | .[:$limit]' | select_fields "$fields"
            ;;
        create)
            trace "pr create repository=$slug"
            require_graphql_quota
            pr_create
            ;;
        view | checks)
            trace "pr $subcommand repository=$slug"
            require_graphql_quota
            case $number in
                '' | *[!0-9]*) unsupported pr "$subcommand" "$number" ;;
            esac
            found=$(seeded "$slug" | jq -c --argjson number "$number" \
                'map(select(.number == $number)) | .[0] // empty')
            [ -n "$found" ] || pr_not_found "$number"
            if [ "$subcommand" = view ]; then
                printf '%s\n' "$found" | select_fields "$fields"
            else
                printf "no checks reported on the '%s' branch\n" \
                    "$(printf '%s\n' "$found" | jq -r .headRefName)" >&2
                exit 1
            fi
            ;;
    esac
}

# `gh pr create -R OWNER/NAME --base B --head H --title T --body-file -`, as
# the app runs it: adds an open pull request of H, by the signed-in account,
# to the seeds and prints its URL, or fails as gh does when H already has an
# open one into B. Its head commit is H's in the working directory, if that
# is a checkout of the repository, as GitHub has it once H is pushed.
pr_create() {
    if [ -z "$base" ] || [ -z "$head" ] || [ -z "$title" ] || [ -z "$slug" ]; then
        printf 'gh: the fixture forge creates a pull request only with -R, --base, --head and --title\n' >&2
        exit 1
    fi
    case $head in
        *:*)
            printf 'gh: the fixture forge creates a pull request only from a branch of %s, not %s\n' "$slug" "$head" >&2
            exit 1
            ;;
    esac
    case $body_file in
        -) body=$(cat) ;;
        '') body= ;;
        *) body=$(cat -- "$body_file") ;;
    esac
    # One creation at a time, each to its own temporary file, so two
    # can't both take a number or lose each other's seed.
    exec 9>>"$config/fixture-forge-create.lock"
    flock 9
    existing=$(seeded "$slug" | jq -r --arg head "$head" --arg base "$base" '
        first(.[] | select(.state == "OPEN" and .headRefName == $head
            and .baseRefName == $base) | .url) // empty')
    if [ -n "$existing" ]; then
        printf 'a pull request for branch "%s" into branch "%s" already exists:\n%s\n' \
            "$head" "$base" "$existing" >&2
        exit 1
    fi
    creation_lost=
    if [ -f "$config/fixture-forge-create-lost" ]; then
        creation_lost="lost $(cat -- "$config/fixture-forge-create-lost")"
        case " $creation_lost " in
            *' made '*) ;;
            *) connection_lost ;;
        esac
    fi
    # gh runs wherever the app or the daemon started it, which needn't be
    # the checkout, so the branch's commit is known only when it is there.
    oid=$(git rev-parse --verify -q "refs/heads/$head^{commit}" 2>/dev/null) \
        || oid=0000000000000000000000000000000000000000
    [ -f "$pull_requests" ] || printf '[]\n' > "$pull_requests"
    next=$(mktemp "$pull_requests.XXXXXX")
    number=$(seeded "$slug" | jq '(map(.number) | max // 0) + 1')
    url=https://github.com/$slug/pull/$number
    updated=$(date -u +%Y-%m-%dT%H:%M:%SZ)
    jq --argjson number "$number" --arg url "$url" --arg title "$title" \
        --arg body "$body" --argjson draft "$draft" --arg head "$head" --arg oid "$oid" \
        --arg base "$base" --arg updated "$updated" --arg login "$login" \
        --arg owner "${slug%%/*}" --arg name "${slug#*/}" '
        . + [{number: $number, url: $url, title: $title, body: $body, state: "OPEN",
              isDraft: $draft, headRefName: $head, headRefOid: $oid, baseRefName: $base,
              updatedAt: $updated, createdAt: $updated, author: {login: $login},
              headRepositoryOwner: {login: $owner}, headRepository: {name: $name},
              statusCheckRollup: []}]' "$pull_requests" > "$next"
    mv -- "$next" "$pull_requests"
    [ -z "$creation_lost" ] || connection_lost
    printf '%s\n' "$url"
}

connection_lost() {
    printf 'error connecting to api.github.com: connection reset by peer\n' >&2
    exit 1
}

review_read() {
    review_section=$1
    case $review_section in
        reviewThreads | comments | reviews)
            if [ -f "$config/fixture-forge-discussion-error" ]; then
                cat -- "$config/fixture-forge-discussion-error" >&2
                exit 1
            fi
            ;;
        activity)
            if [ -f "$config/fixture-forge-activity-error" ]; then
                cat -- "$config/fixture-forge-activity-error" >&2
                exit 1
            fi
            ;;
    esac
    check_seed
    known_issues=$issues
    [ -f "$known_issues" ] || known_issues=/dev/null
    found=$(seeded "$owner/$name" | jq -c --argjson number "${number:-0}" '
        first(.[] | select(.number == $number and (.fixtureReviewFiles | type) == "array")) // empty')
    if [ -z "$found" ]; then
        review_not_found
    fi
    ! "$include" || headers '200 OK' graphql
    printf '%s\n' "$found" | jq -c --arg login "$login" --arg section "$review_section" --argjson offset "${cursor:-0}" \
        --slurpfile issues "$known_issues" "$checks_jq$threads_jq$closes_jq"'
        def timeline:
            .updatedAt as $updated
            | [(.fixtureComments // [] | .[] | {__typename: "IssueComment", isMinimized: false} + .),
               (.fixtureReviews // [] | .[]
                | {__typename: "PullRequestReview", body: "", submittedAt: $updated, isMinimized: false,
                   comments: {totalCount: 0}} + .),
               (.fixtureTimeline // [] | .[])]
            | sort_by(.createdAt // .submittedAt // .commit.committedDate);
        def activity:
            (.url | sub("/pull/[0-9]+$"; "/issues/") | ascii_downcase) as $prefix
            | closes as $closed
            | {number, url, headRefOid, labels: {nodes: (.labels // [])}, milestone: null,
               assignees: {nodes: (.fixtureAssignees // [] | map({login: .}))},
               reviewRequests: {nodes: (.fixtureRequested // [] | map({requestedReviewer: {login: .}}))},
               latestOpinionatedReviews: {nodes: (.fixtureReviews // []
                    | map(select(.state | IN("COMMENTED", "PENDING") | not)) | group_by(.author.login) | map(last))},
               closingIssuesReferences: {nodes: ($issues[0] // []
                    | map(select((.url | ascii_downcase | startswith($prefix))
                        and (.number as $number | any($closed[]; . == $number)))))},
               commits: {nodes: [{commit: {statusCheckRollup:
                    (if (.statusCheckRollup // [] | length) == 0 then null
                     else (.fixtureUnlistedChecks // 0) as $more
                        | {contexts: (.statusCheckRollup | contexts(0) | .totalCount += $more)} end)}}]},
               timelineItems: (timeline | {nodes: .[-60:], pageInfo: {hasPreviousPage: (length > 60)}})};
        def checkout_head:
            {headRefName, headRefOid, maintainerCanModify: false,
             headRef: (if .fixtureHeadBranchDeleted then null else {name: .headRefName} end),
             headRepository: (if .headRepository and .headRepositoryOwner then
                .headRepository.name as $name | .headRepositoryOwner.login as $owner
                | {name: $name, owner: {login: $owner}, viewerPermission: "WRITE",
                   url: "https://github.com/\($owner)/\($name)", sshUrl: "git@github.com:\($owner)/\($name).git"}
              else null end)};
        def connection($nodes; $next):
            {nodes: $nodes, pageInfo: {hasNextPage: ($next != null), endCursor: $next}};
        def reviews(of_kind): .fixtureReviews // []
            | map({authorCanPushToRepository: true} + . | select(of_kind));
        def files: .fixtureReviewFiles
            | connection(.[$offset:$offset + 100];
                if length > $offset + 100 then ($offset + 100 | tostring) else null end);
        {viewerPermission: (.fixtureViewerPermission // "WRITE"),
            viewerDefaultMergeMethod: (.fixtureMergeMethods // ["SQUASH"] | first // "MERGE"),
            mergeCommitAllowed: (.fixtureMergeMethods // ["SQUASH"] | any(. == "MERGE")),
            squashMergeAllowed: (.fixtureMergeMethods // ["SQUASH"] | any(. == "SQUASH")),
            rebaseMergeAllowed: (.fixtureMergeMethods // ["SQUASH"] | any(. == "REBASE"))} as $merges
        | (if $section == "context" then
            with_entries(select(.key | startswith("fixture") | not)) + {viewerDidAuthor: (.author.login == $login),
                mergeStateStatus: (if .state == "OPEN" then .mergeStateStatus // "CLEAN" else "UNKNOWN" end),
                commits: {nodes: [{commit: {statusCheckRollup:
                    (if (.statusCheckRollup // [] | length) == 0 then null
                     else .statusCheckRollup | {state: aggregate, contexts: contexts(0)} end)}}]},
                reviews: connection(reviews(.state == "PENDING") | map({comments: {totalCount: 0}} + .); null), files: files,
                latestOpinionatedReviews: connection(reviews(.state | IN("COMMENTED", "PENDING") | not)
                    | group_by(.author.login) | map(last); null),
                recorded: {nodes: reviews(.state == "COMMENTED"), pageInfo: {hasPreviousPage: false, startCursor: null}},
                history: {nodes: (.fixtureCommits // [.headRefOid] | map({commit: {oid: .}}))}}
         elif $section == "files" then
            {files: files}
         elif $section == "reviewThreads" then
            {reviewThreads: connection(.fixtureReviewThreads // [] | map(seen_thread); null)}
         elif $section == "activity" then
            activity
         elif $section == "reviews" then
            {reviews: connection(.fixtureReviews // [] | map({viewerDidAuthor: (.author.login == $login)} + .); null)}
         elif $section == "comments" then
            {comments: connection(.fixtureComments // [] | map({viewerDidAuthor: (.author.login == $login)} + .); null)}
         elif $section == "checkout" then
            checkout_head
         else
            {($section): connection([]; null)}
         end) as $pr
        | if $section == "checkout" then
            {data: {repository: {viewerPermission: "WRITE", pullRequest: $pr}}}
          else
            {data: {viewer: {login: $login}, repository: ({pullRequest: $pr}
                + (if $section == "context" then $merges else {} end))}}
          end'
}

# What a merge's commit would say, for a seed found by its node id: its
# fixtureMergeMessage, or else its title and number.
merge_message() {
    check_seed
    ! "$include" || headers '200 OK' graphql
    jq -c --arg id "$node" '[.[] | select(.id == $id)] | first
        | {data: {node: (if . == null then null else
            {mergeHeadline: (.fixtureMergeMessage.title // "\(.title) (#\(.number))"),
             mergeBody: (.fixtureMergeMessage.body // "")} end)}}' "$pull_requests"
}

# mergePullRequest on a seed, found by its node id: merged when it is open, at
# the expected head and ready, and otherwise refused in GitHub's words.
merge_pull_request() {
    check_seed
    exec 9>>"$config/fixture-forge-create.lock"
    flock 9
    refusal=$(jq -r --arg id "$node" --arg head "$merge_head" --arg method "$merge_method" '
        [.[] | select(.id == $id)] | first
        | if . == null then "Could not resolve to a node with the global id of \($id)"
          elif .state != "OPEN" then "Pull request is already merged or closed"
          elif .headRefOid != $head then "Head branch was modified. Review and try the merge again."
          elif (.fixtureMergeMethods // ["SQUASH"] | any(. == $method) | not) then
            "\($method | ascii_downcase) merges are not allowed on this repository."
          elif (.mergeStateStatus // "CLEAN") | IN("CLEAN", "HAS_HOOKS", "UNSTABLE") then empty
          else "Pull Request is not mergeable" end' "$pull_requests")
    ! "$include" || headers '200 OK' graphql
    if [ -n "$refusal" ]; then
        jq -nc --arg message "$refusal" '{data: {mergePullRequest: null},
            errors: [{type: "UNPROCESSABLE", path: ["mergePullRequest"], message: $message}]}'
        printf 'gh: %s\n' "$refusal" >&2
        exit 1
    fi
    now=$(date -u +%Y-%m-%dT%H:%M:%SZ)
    next=$(mktemp "$pull_requests.XXXXXX")
    jq --arg id "$node" --arg now "$now" --arg title "$merge_title" --arg body "$merge_body" '
        map(if .id == $id then . + {state: "MERGED", mergedAt: $now, closedAt: $now, updatedAt: $now,
                fixtureMergeMessage: {title: $title, body: $body}}
            else . end)' "$pull_requests" > "$next"
    mv -- "$next" "$pull_requests"
    if [ -f "$issues" ]; then
        next=$(mktemp "$issues.XXXXXX")
        jq --arg id "$node" --arg now "$now" --slurpfile seeds "$pull_requests" "$closes_jq"'
            ($seeds[0] | map(select(.id == $id)) | first) as $merged
            | ($merged.url | sub("/pull/[0-9]+$"; "/issues/") | ascii_downcase) as $prefix
            | ($merged | closes) as $closed
            | map(if .state == "OPEN" and (.url | ascii_downcase | startswith($prefix))
                    and (.number as $number | any($closed[]; . == $number))
                then . + {state: "CLOSED", stateReason: "COMPLETED", updatedAt: $now,
                    fixtureClosedBy: $merged.number}
                else . end)' "$issues" > "$next"
        mv -- "$next" "$issues"
    fi
    jq -nc --arg id "$node" --arg now "$now" '{data: {mergePullRequest: {pullRequest:
        {id: $id, state: "MERGED", updatedAt: $now, mergedAt: $now}}}}'
}

# addComment on a seeded pull request or issue, found by its node id, by the
# viewer.
add_comment() {
    check_seed
    ! "$include" || headers '200 OK' graphql
    if [ -f "$config/fixture-forge-comment-error" ]; then
        refusal=$(cat -- "$config/fixture-forge-comment-error")
        jq -nc --arg message "$refusal" '{data: {addComment: null},
            errors: [{type: "FORBIDDEN", path: ["addComment"], message: $message}]}'
        printf 'gh: %s\n' "$refusal" >&2
        exit 1
    fi
    if [ -f "$config/fixture-forge-comment-lost" ]; then
        printf 'error connecting to api.github.com: connection reset by peer\n' >&2
        exit 1
    fi
    exec 9>>"$config/fixture-forge-create.lock"
    flock 9
    now=$(date -u +%Y-%m-%dT%H:%M:%SZ)
    commented=$pull_requests
    if [ -f "$issues" ] && jq -e --arg id "$node" "$issue_jq"'any(.[]; issue_id == $id)' "$issues" >/dev/null; then
        commented=$issues
    fi
    next=$(mktemp "$commented.XXXXXX")
    jq --arg id "$node" --arg now "$now" --arg login "$login" --arg body "$merge_body" "$issue_jq"'
        map(if (.id // issue_id) == $id then
            (.fixtureComments // [] | length + 1) as $count
            | .updatedAt = $now
            | .fixtureComments += [{id: "IC_fixture\($count)", author: {login: $login}, body: $body,
                createdAt: $now, url: "\(.url)#issuecomment-\($count)"}]
            else . end)' "$commented" > "$next"
    mv -- "$next" "$commented"
    printf '%s\n' '{"data":{"addComment":{"clientMutationId":null}}}'
}

# markFileAsViewed and unmarkFileAsViewed on a seed's fixtureReviewFiles,
# found by the pull request's node id, as the review's viewed marks send them:
# one file by variables, or several as aliases f0, f1, ... of one mutation.
# Each field answers for its own file; one naming a file the pull request
# lacks is null with a NOT_FOUND error at its alias, as GitHub answers.
set_viewed() {
    check_seed
    viewed=VIEWED
    case $query in *unmarkFileAsViewed*) viewed=UNVIEWED ;; esac
    if [ -n "$review_path" ]; then
        marks=$(jq -nc --arg field "$(printf '%s' "$query" | sed -nE 's/.*\{((un)?markFileAsViewed)\(.*/\1/p')" \
            --arg path "$review_path" '[{field: $field, path: $path}]')
    else
        marks=$(jq -nc --arg query "$query" '[$query
            | scan("(f[0-9]+):(?:un)?markFileAsViewed\\(input:\\{pullRequestId:\\$pr,path:(\"(?:[^\"\\\\]|\\\\.)*\")\\}\\)")
            | {field: .[0], path: (.[1] | fromjson)}]')
    fi
    if [ -f "$config/fixture-forge-viewed-error" ]; then
        refusal=$(cat -- "$config/fixture-forge-viewed-error")
        ! "$include" || headers '200 OK' graphql
        jq -nc --argjson marks "$marks" --arg message "$refusal" '
            {data: ($marks | map({(.field): null}) | add),
             errors: [$marks[] | {type: "FORBIDDEN", path: [.field], message: $message}]}'
        printf 'gh: %s\n' "$refusal" >&2
        exit 1
    fi
    exec 9>>"$config/fixture-forge-create.lock"
    flock 9
    next=$(mktemp "$pull_requests.XXXXXX")
    jq --arg id "$node" --argjson marks "$marks" --arg viewed "$viewed" '
        map(if .id == $id then .fixtureReviewFiles |= map(
            .path as $path
            | if any($marks[]; .path == $path) then .viewerViewedState = $viewed else . end)
        else . end)' "$pull_requests" > "$next"
    mv -- "$next" "$pull_requests"
    answer=$(jq -c --arg id "$node" --argjson marks "$marks" '
        ([.[] | select(.id == $id) | .fixtureReviewFiles // [] | .[].path]) as $files
        | [$marks[] | . + {found: (.path as $path | any($files[]; . == $path))}] as $marks
        | {data: ($marks | map({(.field): (if .found then {clientMutationId: null} else null end)}) | add)}
        + ([$marks[] | select(.found | not)
            | {type: "NOT_FOUND", path: [.field],
               message: "Could not resolve to a node with the global id of \($id)"}]
           | if length > 0 then {errors: .} else {} end)' "$pull_requests")
    ! "$include" || headers '200 OK' graphql
    printf '%s\n' "$answer"
    # gh prints a body with errors, then fails.
    if printf '%s' "$answer" | jq -e 'has("errors")' >/dev/null; then
        printf 'gh: Could not resolve to a node with the global id of %s\n' "$node" >&2
        exit 1
    fi
}

# A review write by the viewer: the $mutation of a GraphQL request, or, without
# one, a comment posted alone on pull request $number of $slug. What it names
# is found by node id, and refused as GitHub does when it isn't there, isn't
# the viewer's or isn't pending any more.
review_write() {
    check_seed
    exec 9>>"$config/fixture-forge-create.lock"
    flock 9
    written=$(jq -c --arg mutation "$mutation" --arg variables "$variables" --arg login "$login" \
        --arg url "https://github.com/$slug/pull/$number" --arg now "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$threads_jq"'
        ($variables | split("\u001e") | map(select(. != "") | index("=") as $end
            | {key: .[:$end], value: .[$end + 1:]}) | from_entries) as $in
        | def refuse($type; $message): error({type: $type, message: $message});
        def find($id; nodes): first(path(nodes | select(.id == $id)))
            // refuse("NOT_FOUND"; "Could not resolve to a node with the global id of \u0027\($id)\u0027");
        def pending: find($in.review; .[].fixtureReviews[]?) as $at
            | if getpath($at).state == "PENDING" then $at
              elif $mutation == "deletePullRequestReview" then
                refuse("UNPROCESSABLE"; "Can not delete a non-pending pull request review")
              else refuse("UNPROCESSABLE"; "The review is not pending") end;
        def own_comment: find($in.comment; .[].fixtureReviewThreads[]?.comments.nodes[]) as $at
            | if getpath($at).author.login == $login then $at
              else refuse("FORBIDDEN"; "\($login) does not have the correct permissions to execute `\(
                $mutation[:1] | ascii_upcase)\($mutation[1:])`") end;
        def without_empty_threads: map(if .fixtureReviewThreads then
            .fixtureReviewThreads |= map(select(.comments.nodes | length > 0)) else . end);
        def number: if . then tonumber else null end;
        ([.[] | .fixtureReviews[]?, (.fixtureReviewThreads[]? | ., .comments.nodes[])
            | .id | scan("_fixture([0-9]+)$")[0] | tonumber] | 1 + (max // 0)) as $new
        | def comment($url; $state): {id: "PRRC_fixture\($new)", author: {login: $login}, body: $in.body,
            createdAt: $now, url: "\($url)#discussion_r\($new)", commentState: $state};
        def add_thread($pr; $state):
            ($in.line | number) as $line | ($in.startLine // $in.start_line | number) as $start
            | {id: "PRRT_fixture\($new)", path: $in.path, line: $line, originalLine: $line,
                startLine: $start, originalStartLine: $start, diffSide: ($in.side // "RIGHT"),
                startDiffSide: ($in.startSide // $in.start_side), isOutdated: false, isResolved: false,
                isCollapsed: false, viewerCanResolve: true, viewerCanUnresolve: false,
                comments: {nodes: [comment(.[$pr].url; $state)], pageInfo: {hasNextPage: false, endCursor: null}}}
                as $thread
            | {pr: $pr, seeds: (.[$pr].fixtureReviewThreads += [$thread]), said: [$in.path, $line, $in.body],
               payload: {thread: ($thread | seen_thread)}};
        ({APPROVE: "APPROVED", REQUEST_CHANGES: "CHANGES_REQUESTED", COMMENT: "COMMENTED"}
            | .[$in.event // ""] // "PENDING") as $verdict
        | try (
            if $mutation == "" then
                (map(.url | ascii_downcase) | index($url | ascii_downcase)) as $pr
                | if $pr == null then refuse("NOT_FOUND"; "Not Found") else add_thread($pr; "SUBMITTED") end
                | .payload |= (.thread.comments.nodes[0].id | {id: $new, node_id: .})
            elif $mutation == "addPullRequestReview" then
                find($in.pullRequest; .[])[0] as $pr
                | if any(.[$pr].fixtureReviews[]?; .state == "PENDING" and .author.login == $login) then
                    refuse("UNPROCESSABLE"; "User can only have one pending review per pull request") else . end
                | {id: "PRR_fixture\($new)", url: "\(.[$pr].url)#pullrequestreview-\($new)", state: $verdict,
                    author: {login: $login}, commit: {oid: $in.commit}, body: ($in.body // ""), createdAt: $now,
                    comments: {totalCount: 0}} as $review
                | {pr: $pr, seeds: (.[$pr].fixtureReviews += [$review]), said: [$verdict, $in.commit],
                   payload: {pullRequestReview: $review}}
            elif $mutation == "addPullRequestReviewThread" then add_thread(pending[0]; "PENDING")
            elif $mutation == "addPullRequestReviewThreadReply" then
                (if $in.review then pending | "PENDING" else "SUBMITTED" end) as $state
                | find($in.thread; .[].fixtureReviewThreads[]?) as $at
                | comment(.[$at[0]].url; $state) as $comment
                | {pr: $at[0], seeds: setpath($at + ["comments", "nodes"]; getpath($at).comments.nodes + [$comment]),
                   said: [$in.thread, $in.body], payload: {comment: ($comment | seen)}}
            elif $mutation == "updatePullRequestReviewComment" then
                own_comment as $at | setpath($at + ["body"]; $in.body)
                | {pr: $at[0], seeds: ., said: [$in.comment, $in.body],
                   payload: {pullRequestReviewComment: (getpath($at) | seen)}}
            elif $mutation == "deletePullRequestReviewComment" then
                own_comment as $at
                | {pr: $at[0], seeds: (delpaths([$at]) | without_empty_threads), said: [$in.comment],
                   payload: {clientMutationId: null}}
            elif $mutation == "submitPullRequestReview" then
                pending as $at | getpath($at) as $review
                | setpath($at; $review + {state: $verdict, body: ($in.body // ""), createdAt: $now})
                | (.[$at[0]].fixtureReviewThreads[]?.comments.nodes[] | select(.commentState == "PENDING")
                    | .commentState) = "SUBMITTED"
                | {pr: $at[0], seeds: ., said: [$in.event, $review.commit.oid, $review.comments.totalCount],
                   payload: {pullRequestReview: getpath($at)}}
            elif $mutation == "deletePullRequestReview" then
                pending as $at
                | {pr: $at[0], said: [$in.review], payload: {pullRequestReview: getpath($at)},
                   seeds: (delpaths([$at]) | del(.[$at[0]].fixtureReviewThreads[]?.comments.nodes[]
                       | select(.commentState == "PENDING")) | without_empty_threads)}
            else
                ($mutation == "resolveReviewThread") as $resolved
                | find($in.thread; .[].fixtureReviewThreads[]?) as $at
                | setpath($at; getpath($at) + {isResolved: $resolved, isCollapsed: $resolved,
                    viewerCanResolve: ($resolved | not), viewerCanUnresolve: $resolved})
                | {pr: $at[0], seeds: ., said: [$in.thread], payload: {thread: getpath($at)}}
            end
            | .seeds[.pr] |= (.updatedAt = $now
                | ([.fixtureReviewThreads[]?.comments.nodes[] | select(.commentState == "PENDING")] | length) as $count
                | (.fixtureReviews[]? | select(.state == "PENDING") | .comments.totalCount) = $count)
            | {seeds, said: [(if $mutation == "" then "comment" else $mutation end), .said[]],
               answer: (if $mutation == "" then .payload else {data: {($mutation): .payload}} end)}
        ) catch if type != "object" then error else
            {refusal: .message, said: ["refused", $mutation, .message],
             answer: {data: {($mutation): null}, errors: [. + {path: [$mutation]}]}} end' "$pull_requests")
    log_review_write "$(printf '%s\n' "$written" | jq -r '.said | map(. // "" | tostring | gsub("[\t\n]"; " ")) | join("\t")')"
    refusal=$(printf '%s\n' "$written" | jq -r '.refusal // empty')
    if [ -z "$refusal" ]; then
        next=$(mktemp "$pull_requests.XXXXXX")
        printf '%s\n' "$written" | jq .seeds > "$next"
        mv -- "$next" "$pull_requests"
        limit_after=$config/fixture-review-limit-after
        if [ "$mutation" = addPullRequestReviewThread ] && [ -f "$limit_after" ]; then
            printf '%s\n' "$(($(date +%s) + $(cat -- "$limit_after")))" > "$config/fixture-forge-graphql-reset"
            rm -f -- "$limit_after"
        fi
    elif [ -z "$mutation" ]; then
        rest_not_found
    fi
    if [ -n "$mutation" ]; then set -- '200 OK' graphql; else set -- '201 Created' core; fi
    ! "$include" || headers "$@"
    printf '%s\n' "$written" | jq -c .answer
    if [ -n "$refusal" ]; then
        printf 'gh: %s\n' "$refusal" >&2
        exit 1
    fi
}

# What the Actions job at $endpoint, which a seeded check names, said and when
# its steps ran.
actions_job() {
    name=${endpoint##*/actions/jobs/}
    case $name in
        */logs) name=${name%/logs}.log ;;
        *) name=$name.json ;;
    esac
    case $name in *[!0-9a-z.]*) rest_not_found ;; esac
    [ -f "$config/fixture-forge-job-logs/$name" ] || rest_not_found
    if ! "$escapes" && grep -q "$(printf '\033')" "$config/fixture-forge-job-logs/$name"; then
        printf '%s\n' 'the response contains terminal escape sequences; pass --allow-escape-sequences to output it anyway' >&2
        exit 1
    fi
    cat -- "$config/fixture-forge-job-logs/$name"
}

# The failed jobs of the Actions run at $endpoint run again.
actions_rerun() {
    run=${endpoint%/rerun-failed-jobs}
    run=${run##*/}
    case $run in '' | *[!0-9]*) rest_not_found ;; esac
    check_seed
    if [ -f "$config/fixture-forge-rerun-error" ]; then
        refusal=$(cat -- "$config/fixture-forge-rerun-error")
        jq -cn --arg message "$refusal" '{message: $message, status: "403"}'
        printf 'gh: %s (HTTP 403)\n' "$refusal" >&2
        exit 1
    fi
    exec 9>>"$config/fixture-forge-create.lock"
    flock 9
    next=$(mktemp "$pull_requests.XXXXXX")
    jq --arg run "$run" --arg now "$(date -u +%Y-%m-%dT%H:%M:%SZ)" '
        map(if .statusCheckRollup then .statusCheckRollup |= map(
            if .conclusion == "FAILURE" and (.detailsUrl // "" | contains("/actions/runs/\($run)/job/"))
            then . + {status: "IN_PROGRESS", conclusion: null, startedAt: $now, completedAt: null,
                detailsUrl: (.detailsUrl | sub("/job/(?<job>[0-9]+)$"; "/job/\(.job | tonumber + 1000)"))}
            else . end) else . end)' "$pull_requests" > "$next"
    mv -- "$next" "$pull_requests"
    log_review_write "rerun	$run"
    printf '{}\n'
}

rest_not_found() {
    ! "$include" || headers '404 Not Found' core
    printf '%s' '{"message":"Not Found","documentation_url":"https://docs.github.com/rest","status":"404"}'
    printf '%s\n' 'gh: Not Found (HTTP 404)' >&2
    exit 1
}

review_not_found() {
    # GitHub answers 200 with an error; gh prints it and fails.
    message="Could not resolve to a PullRequest with the number of ${number:-0}."
    ! "$include" || headers '200 OK' graphql
    printf '{"data":{"repository":{"pullRequest":null}},"errors":[{"type":"NOT_FOUND","path":["repository","pullRequest"],"locations":[{"line":1,"column":1}],"message":"%s"}]}\n' "$message"
    printf 'gh: %s\n' "$message" >&2
    exit 1
}

api() {
    include=false method= endpoint= query= number= cursor= fields=false owner= name= limit=50
    mutation= variables= slug= node= review_path= branches= numbers= merge_head= merge_method= merge_title= merge_body=
    search_open= search_all= search_text= open_cursor= open_limit=50 all_limit=100 if_none_match=
    projection=. escapes=false
    while [ "$#" -gt 0 ]; do
        case $1 in
            -i | --include) include=true ;;
            --allow-escape-sequences) escapes=true ;;
            -X | --method) need "$#" "$1"; shift; method=$1 ;;
            -H | --header)
                need "$#" "$1"
                shift
                case $1 in
                    [Ii][Ff]-[Nn]one-[Mm]atch:*) if_none_match=$(printf '%s' "${1#*:}" | sed 's/^ *//') ;;
                esac
                ;;
            -q | --jq) need "$#" "$1"; shift; projection=$1 ;;
            --hostname | --input | -t | --template | --cache) need "$#" "$1"; shift ;;
            -f | --raw-field | -F | --field)
                need "$#" "$1"
                shift
                variables=$variables$1$separator
                case $1 in
                    query=*) query=${1#query=} ;;
                    number=*) number=${1#number=} ;;
                    cursor=*) cursor=${1#cursor=} ;;
                    owner=*) owner=${1#owner=} ;;
                    name=*) name=${1#name=} ;;
                    limit=*) limit=${1#limit=} ;;
                    open=*) search_open=${1#open=} ;;
                    all=*) search_all=${1#all=} ;;
                    searchText=*) search_text=${1#searchText=} ;;
                    openLimit=*) open_limit=${1#openLimit=} ;;
                    openCursor=*) open_cursor=${1#openCursor=} ;;
                    allLimit=*) all_limit=${1#allLimit=} ;;
                    pullRequest=*) node=${1#pullRequest=} ;;
                    pr=*) node=${1#pr=} ;;
                    pull=*) node=${1#pull=} ;;
                    issue=*) node=${1#issue=} ;;
                    path=*) review_path=${1#path=} ;;
                    head=*) merge_head=${1#head=} ;;
                    method=*) merge_method=${1#method=} ;;
                    headline=*) merge_title=${1#headline=} ;;
                    body=*) merge_body=${1#body=} ;;
                    # A branch lookup's names, one per line: git allows no
                    # control character in one.
                    b[0-9]*=*) branches="$branches${1%%=*}	${1#*=}
" ;;
                    # A lookup by number's aliases and numbers, one per line.
                    p[0-9]*=*) numbers="$numbers${1%%=*}	${1#*=}
" ;;
                esac
                fields=true
                ;;
            -*) ;;
            *) endpoint=$1 ;;
        esac
        shift
    done
    # The one field a review's mutation asks for.
    case $query in 'mutation('*) mutation=${query#*\{}; mutation=${mutation%%\(*} ;; esac
    # As in gh, parameters make a request a POST unless a method is given.
    if [ -z "$method" ]; then
        if "$fields"; then method=POST; else method=GET; fi
    fi
    if [ "$endpoint" = graphql ] && [ -n "$search_open" ]; then
        # The Work board's authored listing: both searches name the
        # repository as repo:OWNER/NAME and the viewer as @me. Its first
        # request holds both searches; the open search's further pages come
        # alone, from the offset its cursor names.
        slug=$(printf '%s\n' "$search_open" | sed -nE 's#.*repo:([^ ]+).*#\1#p')
        # Asked for summaries, it counts checks without listing them.
        first=false
        [ -z "$search_all" ] || first=true
        counted=false
        case $query in *CagentsAuthoredSummaries*) counted=true ;; esac
        if "$counted" && ! "$first"; then
            trace "api graphql CagentsAuthoredSummariesPage repository=$slug cursor=$open_cursor"
        elif "$counted"; then
            trace "api graphql CagentsAuthoredSummaries repository=$slug"
        elif "$first"; then
            trace "api graphql CagentsAuthoredPullRequests repository=$slug"
        else
            trace "api graphql CagentsAuthoredOpenPullRequests repository=$slug cursor=$open_cursor"
        fi
        if [ -f "$config/fixture-forge-listing-error" ]; then
            cat -- "$config/fixture-forge-listing-error" >&2
            exit 1
        fi
        require_graphql_quota "$include"
        check_seed
        ! "$include" || headers '200 OK' graphql
        seeded "$slug" | jq -c --arg login "$login" --argjson open "$open_limit" \
            --argjson all "${all_limit:-0}" --argjson from "${open_cursor:-0}" \
            --argjson first "$first" --argjson counted "$counted" "$checks_jq"'
            map(select(.author.login == $login)) | sort_by(.updatedAt) | reverse
            | (map(select(.state == "OPEN"))) as $opened
            | {open: {
                pageInfo: {hasNextPage: (($opened | length) > $from + $open),
                    endCursor: (($from + $open) | tostring)},
                nodes: ($opened | .[$from:$from + $open] | map(authored
                    + if $counted then authored_state(counted)
                      else {body} + authored_state(contexts(0)) end))}} as $page
            | if $first then
                {data: ({viewer: {login: $login}, all: {nodes: (.[:$all] | map(authored))}} + $page)}
              else {data: ({viewer: {login: $login}} + $page)} end'
        return
    fi
    if [ "$endpoint" = graphql ]; then
        operation=$(printf '%s\n' "$query" | sed -nE '1s/^[[:space:]]*(query|mutation)[[:space:]]+([A-Za-z0-9_]+).*/\2/p')
        trace "api graphql ${operation:-anonymous} repository=$owner/$name"
        require_graphql_quota "$include"
        case $query in
            'query SidebarPullRequests('*)
                # The open page with its aggregate check state, and recent
                # history in any state without it.
                check_seed
                ! "$include" || headers '200 OK' graphql
                seeded "$owner/$name" | jq -c --argjson limit "$limit" "$checks_jq"'
                    map(.headRepository.owner = .headRepositoryOwner) as $seeds
                    | {data: {rateLimit: {cost: 1}, repository: {
                        open: {nodes: ($seeds | map(select(.state == "OPEN")) | .[:$limit]
                            | map(.commits = {nodes: [{commit: {statusCheckRollup:
                                (if (.statusCheckRollup // [] | length) == 0 then null
                                 else {state: (.statusCheckRollup | aggregate)} end)}}]}))},
                        history: {nodes: ($seeds | .[:$limit]
                            | map(del(.statusCheckRollup, .commits)))}}}}'
                ;;
            'query CagentsBranchPullRequests('*)
                # Attached checkouts' pull requests, each branch's seeds under
                # its variable's name, most recently updated first, with the
                # check state of a head branch that still points at them.
                check_seed
                ! "$include" || headers '200 OK' graphql
                seeded "$owner/$name" | jq -c --arg branches "$branches" "$checks_jq"'
                    . as $seeds
                    | ($branches | split("\n") | map(select(length > 0) | split("\t"))) as $asked
                    | {data: {rateLimit: {cost: 1}, repository: ($asked | map({key: .[0], value: {nodes:
                        (.[1] as $branch | $seeds | map(select(.headRefName == $branch))
                        | sort_by(.updatedAt) | reverse
                        | map(with_entries(select(.key | startswith("fixture") | not))
                            | .headRepository.owner = .headRepositoryOwner
                            | .headRef = {target: {oid: .headRefOid, statusCheckRollup:
                                (if (.statusCheckRollup // [] | length) == 0 then null
                                 else {state: (.statusCheckRollup | aggregate)} end)}}
                            | del(.statusCheckRollup)))}}) | from_entries)}}'
                ;;
            'query CagentsCreatedPullRequest('*)
                # The pull requests from one branch, newest first.
                if grep -qsw unread "$config/fixture-forge-create-lost"; then connection_lost; fi
                check_seed
                ! "$include" || headers '200 OK' graphql
                seeded "$owner/$name" | jq -c --arg head "$merge_head" "$checks_jq"'
                    {data: {repository: {pullRequests: {nodes: (
                        map(select(.headRefName == $head))
                        | sort_by(.createdAt) | reverse
                        | map(with_entries(select(.key | startswith("fixture") | not))
                            | .headRepository.owner = .headRepositoryOwner
                            | .headRef = {target: {oid: .headRefOid, statusCheckRollup:
                                (if (.statusCheckRollup // [] | length) == 0 then null
                                 else {state: (.statusCheckRollup | aggregate)} end)}}
                            | del(.statusCheckRollup)))}}}}'
                ;;
            'query CagentsAuthoredChecks('*)
                # The Work board's open pull requests whose checks moved since
                # it last listed them, each seed under its alias.
                check_seed
                ! "$include" || headers '200 OK' graphql
                seeded "$owner/$name" | jq -c --arg numbers "$numbers" "$checks_jq"'
                    . as $seeds
                    | ($numbers | split("\n") | map(select(length > 0) | split("\t"))) as $asked
                    | {data: {repository: ($asked | map(.[1] as $number | {key: .[0], value: ($seeds
                        | map(select((.number | tostring) == $number)) | first
                        | if . == null then null else authored + {body} + authored_state(contexts(0)) end)}) | from_entries)}}'
                ;;
            'query CagentsNumbered('*)
                # What a conversation named by number, each under its alias:
                # a seeded pull request, else a seeded issue, else null with
                # GitHub's NOT_FOUND error at its alias, and gh then exits 1.
                check_seed
                ! "$include" || headers '200 OK' graphql
                # Asked for their contexts, pull requests list their checks.
                case $query in *'contexts('*) listed=true ;; *) listed=false ;; esac
                found_issues=$(seeded_issues "$owner/$name")
                answer=$(seeded "$owner/$name" | jq -c --arg numbers "$numbers" \
                    --argjson issues "$found_issues" --argjson listed "$listed" "$checks_jq"'
                    . as $seeds
                    | ($numbers | split("\n") | map(select(length > 0) | split("\t"))) as $asked
                    | ($asked | map(.[1] as $number | [.[0], ($seeds
                        | map(select((.number | tostring) == $number)) | first
                        | if . == null then
                            ($issues | map(select((.number | tostring) == $number)) | first
                            | if . == null then null else
                                {__typename: "Issue", number, title, state,
                                 stateReason: (.stateReason // (if .state == "CLOSED" then "COMPLETED" else null end)),
                                 url, updatedAt, author: (.author // {login: "octocat"})} end)
                          else
                            with_entries(select(.key | startswith("fixture") | not))
                            | .__typename = "PullRequest"
                            | .headRepository.owner = .headRepositoryOwner
                            | merge_state as $merge
                            | (.statusCheckRollup // []) as $rollup
                            | (if ($rollup | length) == 0 then null
                               else {state: ($rollup | aggregate)} end) as $state
                            | if $listed then .mergeStateStatus = $merge | .commits = {nodes: [{commit: {statusCheckRollup:
                                (if $state == null then null
                                 else $state + {contexts: ($rollup | contexts(0))} end)}}]}
                              else .headRef = {target: {oid: .headRefOid, statusCheckRollup: $state}} end
                            | del(.statusCheckRollup) end)])) as $found
                    | {data: {rateLimit: {cost: 1}, repository: ($found | map({key: .[0], value: .[1]}) | from_entries)}}
                    + (($found | map(select(.[1] == null)
                        | {type: "NOT_FOUND", path: ["repository", .[0]],
                           message: "Could not resolve to an issue or pull request."})) as $errors
                       | if ($errors | length) > 0 then {errors: $errors} else {} end)')
                printf '%s\n' "$answer"
                case $answer in *'"errors":'*) exit 1 ;; esac
                ;;
            'query CagentsIssueStatus('*)
                # Where each number stands: a seeded pull request, else a
                # seeded issue with what closed it and the pull requests that
                # name it, else null with GitHub's NOT_FOUND error at its
                # alias, and gh then exits 1.
                check_seed
                found_issues=$(seeded_issues "$owner/$name")
                ! "$include" || headers '200 OK' graphql
                answer=$(seeded "$owner/$name" | jq -c --arg numbers "$numbers" \
                    --arg repository "$owner/$name" --argjson issues "$found_issues" "$closes_jq"'
                    . as $seeds
                    | def pull_request: {__typename: "PullRequest", number, url, state, baseRefName,
                        repository: {nameWithOwner: $repository, defaultBranchRef: {name: "main"}}};
                    def closer:
                        if . == null then null
                        elif type == "number" then . as $number
                            | $seeds | map(select(.number == $number) | pull_request) | first
                        else {__typename: "Commit", oid: ., url: "https://github.com/\($repository)/commit/\(.)",
                            repository: {nameWithOwner: $repository}} end;
                    ($numbers | split("\n") | map(select(length > 0) | split("\t"))) as $asked
                    | ($asked | map((.[1] | tonumber) as $number | [.[0],
                        (($seeds | map(select(.number == $number) | pull_request + {title}) | first)
                        // ($issues | map(select(.number == $number)
                            | {__typename: "Issue", number, title, url, state,
                               repository: {nameWithOwner: $repository},
                               stateReason: (.stateReason // (if .state == "CLOSED" then "COMPLETED" else null end)),
                               timelineItems: {nodes: (if .state == "CLOSED" then
                                   [{__typename: "ClosedEvent", closer: (.fixtureClosedBy | closer)}] else [] end)},
                               closedByPullRequestsReferences: {
                                   nodes: ($seeds | map(select(.state != "CLOSED" and any(closes[]; . == $number))
                                       | pull_request)),
                                   pageInfo: {hasNextPage: false}}}) | first))])) as $found
                    | {data: {repository: ({nameWithOwner: $repository}
                        + ($found | map({key: .[0], value: .[1]}) | from_entries))}}
                    + (($found | map(select(.[1] == null)
                        | {type: "NOT_FOUND", path: ["repository", .[0]],
                           message: "Could not resolve to an issue or pull request."})) as $errors
                       | if ($errors | length) > 0 then {errors: $errors} else {} end)')
                printf '%s\n' "$answer"
                case $answer in *'"errors":'*) exit 1 ;; esac
                ;;
            'query CagentsPrStatus('*)
                # On-demand pull request status for `cagents gh pr-status`:
                # a seeded pull request with its head commit's check rollup, or
                # GitHub's NOT_FOUND error when no seed matches.
                check_seed
                case ${number:-} in
                    '' | *[!0-9]*) review_not_found ;;
                esac
                found=$(seeded "$owner/$name" | jq -c --argjson number "$number" \
                    'first(.[] | select(.number == $number)) // empty')
                [ -n "$found" ] || review_not_found
                ! "$include" || headers '200 OK' graphql
                printf '%s\n' "$found" | jq -c "$checks_jq"'
                    (.headRefOid // "0000000000000000000000000000000000000000") as $oid
                    | {data: {rateLimit: {cost: 1}, repository: {pullRequest: {
                        number,
                        title,
                        url,
                        state,
                        isDraft: (.isDraft // false),
                        headRefName,
                        headRefOid: $oid,
                        baseRefName,
                        mergeable: (.mergeable // (if .state == "OPEN" then "MERGEABLE" else "UNKNOWN" end)),
                        mergeStateStatus: (if .state == "OPEN" then merge_state else (.mergeStateStatus // "UNKNOWN") end),
                        reviewDecision: (.reviewDecision // null),
                        updatedAt,
                        commits: {nodes: [{commit: {
                            oid: $oid,
                            statusCheckRollup: (if (.statusCheckRollup // [] | length) == 0 then null
                                else .statusCheckRollup | {state: aggregate, contexts: (contexts(0) | del(.totalCount))} end)
                        }}]}
                    }}}}'
                ;;
            'query CagentsPullRequestsByNumber('*)
                # As releases before CagentsNumbered ask: pull requests a
                # conversation named, each seed under its alias; a number no
                # seed has is null with GitHub's NOT_FOUND error at its alias,
                # and gh then exits 1.
                check_seed
                ! "$include" || headers '200 OK' graphql
                answer=$(seeded "$owner/$name" | jq -c --arg numbers "$numbers" "$checks_jq"'
                    . as $seeds
                    | ($numbers | split("\n") | map(select(length > 0) | split("\t"))) as $asked
                    | ($asked | map(.[1] as $number | [.[0], ($seeds
                        | map(select((.number | tostring) == $number)) | first
                        | if . == null then null else
                            with_entries(select(.key | startswith("fixture") | not))
                            | .headRepository.owner = .headRepositoryOwner
                            | .headRef = {target: {oid: .headRefOid, statusCheckRollup:
                                (if (.statusCheckRollup // [] | length) == 0 then null
                                 else {state: (.statusCheckRollup | aggregate)} end)}}
                            | del(.statusCheckRollup) end)])) as $found
                    | {data: {rateLimit: {cost: 1}, repository: ($found | map({key: .[0], value: .[1]}) | from_entries)}}
                    + (($found | map(select(.[1] == null)
                        | {type: "NOT_FOUND", path: ["repository", .[0]],
                           message: "Could not resolve to a PullRequest."})) as $errors
                       | if ($errors | length) > 0 then {errors: $errors} else {} end)')
                printf '%s\n' "$answer"
                case $answer in *'"errors":'*) exit 1 ;; esac
                ;;
            *'pullRequests(first:'*)
                # The pull request browser, and the review-request poll, which
                # also asks who is reading: the seeded open pull requests, in
                # file order, fifty a page from the offset in the cursor. A
                # seed's fixtureReviewRequests, how many times the viewer was
                # asked to review it, makes it a current request for the poll.
                check_seed
                viewer=
                case $query in
                    *'viewer{id login}'*) viewer='"viewer":{"id":"'$viewer_id'","login":"'$login'"},' ;;
                esac
                poll=false
                case $query in 'query CagentsReviewRequests('*) poll=true ;; esac
                "$poll" || require_browser_first_page
                ! "$include" || headers '200 OK' graphql
                page=$(seeded "$owner/$name" | jq -c --argjson from "${cursor:-0}" \
                    --argjson poll "$poll" --arg reviewer "$viewer_id" "$browser_jq"'
                    map(select(.state == "OPEN"))
                    | pull_request_page($from;
                        if $poll then
                            {number, title, url, isDraft: (.isDraft // false), author,
                             viewerLatestReviewRequest:
                                (if (.fixtureReviewRequests // 0) > 0 then
                                    {id: ("RR_fixture" + (.number | tostring)), asCodeOwner: false,
                                     requestedReviewer: {__typename: "User", id: $reviewer}}
                                 else null end)}
                        else
                            browser_row
                        end)')
                printf '{"data":{%s"repository":{"pullRequests":%s}}}\n' "$viewer" "$page"
                ;;
            'query CagentsReviewRequestHistory('*)
                # A seed's fixtureReviewRequests requested-reviewer events, all
                # naming the viewer: two or more make it re-requested.
                check_seed
                found=$(seeded "$owner/$name" | jq -c --argjson number "${number:-0}" \
                    'map(select(.number == $number)) | .[0] // empty')
                [ -n "$found" ] || pr_not_found "${number:-0}"
                ! "$include" || headers '200 OK' graphql
                printf '%s\n' "$found" | jq -c --arg reviewer "$viewer_id" --arg login "$login" '
                    (.fixtureReviewRequests // 0) as $count
                    | {data: {rateLimit: {cost: 1}, viewer: {id: $reviewer, login: $login},
                        repository: {pullRequest: {
                            viewerLatestReviewRequest: (if $count > 0 then
                                {id: ("RR_fixture" + (.number | tostring)), asCodeOwner: false,
                                 requestedReviewer: {__typename: "User", id: $reviewer}} else null end),
                            timelineItems: {nodes: [range($count) as $i |
                                {id: ("RRE_fixture" + (.number | tostring) + "_" + ($i | tostring)),
                                 createdAt: (1793491200 + $i * 86400 | todate),
                                 requestedReviewer: {__typename: "User", id: $reviewer}}],
                                pageInfo: {hasPreviousPage: false, startCursor: null}}}}}}'
                ;;
            'query CagentsIssues('* | 'query CagentsIssueSearch('*)
                # A page of issues, newest first: the open or the closed ones,
                # or those whose title or author a search names.
                author= title= wanted=OPEN slug=$owner/$name connection=issues
                case $query in *states:CLOSED*) wanted=CLOSED ;; esac
                case $query in
                    'query CagentsIssueSearch('*)
                        connection=search
                        scope=${search_text%% *}
                        slug=${scope#repo:}
                        case $search_text in *' is:closed '*) wanted=CLOSED ;; esac
                        terms=${search_text#*sort:created-desc }
                        case $terms in
                            author:*) author=${terms#author:} ;;
                            *) title=${terms#\"}; title=${title%\" in:title} ;;
                        esac
                        ;;
                esac
                found_issues=$(seeded_issues "$slug")
                ! "$include" || headers '200 OK' graphql
                printf '%s\n' "$found_issues" | jq -c --argjson from "${cursor:-0}" --arg state "$wanted" \
                    --arg author "$author" --arg title "$title" --arg connection "$connection" "$browser_jq$issue_jq"'
                    map(select(.state == $state
                        and ($author == "" or ((.author.login // "octocat") | ascii_downcase) == ($author | ascii_downcase))
                        and (.title | ascii_downcase | contains($title | ascii_downcase))))
                    | sort_by(-.number) | pull_request_page($from; issue_row)
                    | if $connection == "search" then {data: {search: .}}
                      else {data: {repository: {issues: .}}} end'
                ;;
            'query CagentsIssue('*) issue_read ;;
            'mutation('*'){closeIssue('* | 'mutation('*'){reopenIssue('*) set_issue_state ;;
            *'search(type:ISSUE,query:$searchText,'*)
                # The PR browser sends the repository and one title phrase or
                # author as a variable. Keep the same page order as the open list.
                require_browser_first_page
                scope=${search_text%% *}
                slug=${scope#repo:}
                terms=${search_text#"$scope is:pr is:open sort:created-desc "}
                author= title=
                case $terms in
                    author:*) author=${terms#author:} ;;
                    \"*\"' in:title')
                        title=${terms#\"}
                        title=${title%\" in:title}
                        ;;
                    *) unsupported api graphql 'pull request browser search' ;;
                esac
                check_seed
                ! "$include" || headers '200 OK' graphql
                seeded "$slug" | jq -c --argjson from "${cursor:-0}" --arg author "$author" \
                    --arg title "$title" "$browser_jq"'
                    map(select(.state == "OPEN")
                        | select(if $author != "" then
                            ((.author.login // "") | ascii_downcase) == ($author | ascii_downcase)
                          else (.title | ascii_downcase | contains($title | ascii_downcase)) end))
                    | {data: {search: pull_request_page($from; browser_row)}}'
                ;;
            *'pullRequest(number:$number){id number title state isDraft headRefName'*)
                require_browser_first_page
                check_seed
                ! "$include" || headers '200 OK' graphql
                seeded "$owner/$name" | jq -c --argjson number "${number:-0}" "$browser_jq"'
                    {data: {repository: {pullRequest:
                        (map(select(.number == $number) | browser_row) | first // null)}}}'
                ;;
            'query CagentsPullRequestChecks('*)
                # The Work board's further pages of a seeded rollup.
                check_seed
                found=$(seeded "$owner/$name" | jq -c --argjson number "${number:-0}" \
                    'map(select(.number == $number)) | .[0] // empty')
                [ -n "$found" ] || unsupported api graphql CagentsPullRequestChecks
                ! "$include" || headers '200 OK' graphql
                printf '%s\n' "$found" | jq -c --argjson from "${cursor:-0}" "$checks_jq"'
                    {data: {repository: {pullRequest: {commits: {nodes: [{commit: {oid: .headRefOid,
                        statusCheckRollup: {contexts: (.statusCheckRollup // [] | contexts($from)
                            | del(.totalCount))}}}]}}}}}'
                ;;
            'query CagentsBaseChecks('*)
                # How a pull request's checks fare without its changes.
                check_seed
                base_checks=$config/fixture-forge-base-checks.json
                [ -f "$base_checks" ] || base_checks=/dev/null
                ! "$include" || headers '200 OK' graphql
                jq -cn --slurpfile checks "$base_checks" "$checks_jq"'
                    ($checks[0] // []) as $checks
                    | {data: {repository: {
                        ref: {target: {history: {nodes: [{statusCheckRollup:
                            (if ($checks | length) == 0 then null
                             else {contexts: ($checks | contexts(0))} end)}]}}},
                        pullRequest: {commits: {nodes: []}}}}}'
                ;;
            'query CagentsPullRequestActivity('*) review_read activity ;;
            'query('*'pullRequest(number:$number){headRefName headRefOid maintainerCanModify '*) review_read checkout ;;
            'query('*'pullRequest(number:$number){'*'reviews(first:10,'*) review_read context ;;
            'query('*'pullRequest(number:$number){...Reviewed}'*) review_read context ;;
            'query('*'pullRequest(number:$number){files(first:100,'*) review_read files ;;
            'query('*'pullRequest(number:$number){reviewThreads(first:50,'*) review_read reviewThreads ;;
            'query('*'pullRequest(number:$number){comments(first:50,'*) review_read comments ;;
            'query('*'pullRequest(number:$number){reviews(first:50,'*) review_read reviews ;;
            'mutation($pullRequest:ID!,$path:String!){markFileAsViewed('* \
                | 'mutation($pullRequest:ID!,$path:String!){unmarkFileAsViewed('* \
                | 'mutation($pr:ID!){f0:markFileAsViewed('* \
                | 'mutation($pr:ID!){f0:unmarkFileAsViewed('*) set_viewed ;;
            'mutation('*'){mergePullRequest('*) merge_pull_request ;;
            'mutation('*'){addComment('*) add_comment ;;
            'mutation('*'){addPullRequestReview('* | 'mutation('*'){addPullRequestReviewThread('* \
                | 'mutation('*'){addPullRequestReviewThreadReply('* \
                | 'mutation('*'){updatePullRequestReviewComment('* \
                | 'mutation('*'){deletePullRequestReviewComment('* \
                | 'mutation('*'){submitPullRequestReview('* | 'mutation('*'){deletePullRequestReview('* \
                | 'mutation('*'){resolveReviewThread('* | 'mutation('*'){unresolveReviewThread('*) review_write ;;
            'query('*'){node(id:$pullRequest){... on PullRequest{mergeHeadline:'*) merge_message ;;
            *'pullRequest(number:'*) review_not_found ;;
            *) unsupported api graphql ;;
        esac
        return
    fi
    trace "api $method ${endpoint%%\?*}"
    case $method:$endpoint in
        GET:repos/*/issues\?*)
            # The most recently updated issues and pull requests, the
            # viewer's with creator=, whose validator changes with the seeded
            # pull requests it covers.
            slug=${endpoint#repos/}
            slug=${slug%%/issues*}
            creator=$(printf '%s\n' "$endpoint" | sed -nE 's#.*[?&]creator=([^&]+).*#\1#p')
            per_page=$(printf '%s\n' "$endpoint" | sed -nE 's#.*[?&]per_page=([0-9]+).*#\1#p')
            check_seed
            page=$(seeded "$slug" | jq -c --arg creator "$creator" --argjson limit "${per_page:-30}" '
                map(select($creator == "" or .author.login == $creator))
                | sort_by(.updatedAt) | reverse | .[:$limit]
                | map({number, title, state: (if .state == "OPEN" then "open" else "closed" end),
                    updated_at: .updatedAt, html_url: .url, pull_request: {html_url: .url}})')
            etag="W/\"$(printf '%s' "$page" | cksum | cut -d' ' -f1)\""
            if [ "$if_none_match" = "$etag" ]; then
                ! "$include" || headers '304 Not Modified' core
                printf '%s\n' 'gh: HTTP 304' >&2
                exit 1
            fi
            if "$include"; then
                headers '200 OK' core | sed '$d'
                printf 'Etag: %s\r\n\r\n' "$etag"
            fi
            printf '%s\n' "$page"
            ;;
        GET:repos/*/releases | GET:repos/*/releases\?*)
            ! "$include" || headers '200 OK' core
            printf '[]\n'
            ;;
        GET:repos/*/*/pulls/* | GET:repos/*/*/issues/*)
            # One pull request or issue, as a saved command reads what it runs
            # on; see command_context.rs. The issues endpoint answers for pull requests too.
            slug=${endpoint#repos/}
            number=${slug##*/}
            slug=${slug%/*}
            kind=${slug##*/}
            slug=${slug%/*}
            case $number in '' | *[!0-9]*) rest_not_found ;; esac
            check_seed
            item=$(seeded "$slug" | jq -c --argjson number "$number" --arg kind "$kind" '
                map(select(.number == $number)) | .[0] // empty
                | (.url | split("/") | .[3:5] | join("/")) as $base
                | {number, title, body: (.body // null), html_url: .url, updated_at: .updatedAt,
                    state: (if .state == "OPEN" then "open" else "closed" end)}
                    + if $kind == "issues" then {pull_request: {html_url: .url}} else {
                        merged: (.state == "MERGED"), draft: (.isDraft // false),
                        mergeable: null, mergeable_state: "unknown",
                        head: {ref: .headRefName, sha: .headRefOid,
                            repo: {full_name: "\(.headRepositoryOwner.login)/\(.headRepository.name)"}},
                        base: {ref: .baseRefName, repo: {full_name: $base}}} end')
            if [ -z "$item" ] && [ "$kind" = issues ]; then
                found_issues=$(seeded_issues "$slug")
                item=$(printf '%s\n' "$found_issues" | jq -c --argjson number "$number" '
                    map(select(.number == $number)) | .[0] // empty
                    | {number, title, body: (.body // null), html_url: .url, updated_at: .updatedAt,
                        state: (.state | ascii_downcase)}')
            fi
            [ -n "$item" ] || rest_not_found
            ! "$include" || headers '200 OK' core
            printf '%s\n' "$item" | jq -c "$projection"
            ;;
        GET:repos/*/actions/jobs/*) actions_job ;;
        POST:repos/*/actions/runs/*/rerun-failed-jobs) actions_rerun ;;
        POST:repos/*/pulls/*/comments)
            slug=${endpoint#repos/}
            slug=${slug%%/pulls/*}
            number=${endpoint%/comments}
            number=${number##*/}
            review_write
            ;;
        *) rest_not_found ;;
    esac
}

case ${1:-} in
    --version | version)
        printf '%s\n' 'gh version 2.102.0 (2026-09-30)' \
            'https://github.com/cli/cli/releases/tag/v2.102.0'
        ;;
    auth)
        shift
        [ "${1:-}" = status ] || unsupported auth "$@"
        shift
        trace "auth status"
        auth_status "$@"
        ;;
    repo)
        shift
        [ "${1:-}" = view ] || unsupported repo "$@"
        shift
        trace "repo view"
        require_graphql_quota
        repo_view "$@"
        ;;
    pr) shift; pr "$@" ;;
    api) shift; api "$@" ;;
    *) unsupported "$@" ;;
esac
