# `release ship`, sourced by scripts/release and made of the steps of its other
# commands: from a commit of main, once GitHub has built and tested it, to a
# nightly, which those who get nightlies are offered. Offering that to everybody is left to a person who has
# used it. Where a release stands is read from GitHub each time, so a ship that was
# interrupted goes on from there, on any computer.

CANARY_WORKFLOW=release-canary.yml
SHIP_POLL_SECONDS=${CAGENTS_RELEASE_POLL_SECONDS:-15}
# How often in a row GitHub may show no run, or not answer, before ship gives up.
SHIP_POLL_LIMIT=12
# Between two looks at tests and builds, which take most of an hour.
SHIP_WAIT_SECONDS=$((SHIP_POLL_SECONDS * 4))
# How many runs ship starts to build one commit, as GitHub may have no Mac for one.
SHIP_BUILDS=3
# How many looks in a row a rehearsal may stay without an answer: three hours, as
# one may take two and first waits for room on the build host.
SHIP_REHEARSAL_LOOKS=180
# How many of main's newest commits it chooses from when none is ready.
SHIP_CANDIDATES=30
STEP_STARTED=0
# The release that never moves and holds no version of cagents, only this file:
# it names the version offered to those who get nightlies. It is no more signed
# than GitHub's own latest release is; the version it names is.
NIGHTLY_RELEASE=nightly
NIGHTLY_FILE=cagents-nightly.json
# What a new one is called until all of it is there; only then does it take the
# place of the old one, so nothing ever forgets which nightly was withheld.
NIGHTLY_UPLOADING=cagents-nightly.uploading.json
# Says whether updates to a commit's files were rehearsed, and has that done.
REHEARSAL=$ROOT_DIR/scripts/release-rehearsal
# Whether the chosen commit has all it needs, and what is known of one that has not.
SHIP_READY=true TESTS='' TESTS_URL='' OLDER_TESTS_READ=false BUILD='' BUILD_RUN='' BUILD_DETAIL=''
# How the rehearsals of the complete commits stand, as release-rehearsal prints them.
STANDINGS=''
# What main's sentinel found of it, of which commit, where, and the first error.
CHECK='' CHECK_COMMIT='' CHECK_URL='' CHECK_TEXT=''
# The runs of the automatic builds it named as those it would cancel.
DISPLACED=''

duration() {
    if (($1 < 60)); then printf '%d s' "$1"; else printf '%d min %02d s' $(($1 / 60)) $(($1 % 60)); fi
}

# How far apart two commits are, roughly.
age() {
    local minutes=$(($1 > 0 ? $1 / 60 : 0))
    if ((minutes < 60)); then printf '%d min' "$minutes"; else printf '%d h %02d min' $((minutes / 60)) $((minutes % 60)); fi
}

# Says that a step is done, and how long it took.
step() {
    printf '%s (%s)\n' "$1" "$(duration $((SECONDS - STEP_STARTED)))"
    STEP_STARTED=$SECONDS
}

# One ship at a time on a computer, run with main's release tooling: from a
# checkout whose own differs, it goes on in a worktree of main it keeps for this.
prepare_ship() {
    local changed main repository worktree
    if [[ -z ${CAGENTS_SHIP_RELAUNCHED:-} ]]; then
        mkdir -p -- "$BUNDLES"
        # The lock stays with the process through the exec below.
        exec 8>"$BUNDLES/.ship.lock"
        flock -n 8 || fail 'another release ship is running on this computer'
        main=$(main_on_origin) || exit 1
        changed=$(tooling_changes "$main") || exit 1
        if [[ -n $changed ]]; then
            repository=$(main_worktree)
            worktree=$repository/.worktrees/ship
            printf 'Going on with the release tooling of main, in %s.\n' "$worktree"
            if [[ -e $worktree ]]; then
                git -C "$worktree" checkout --quiet --detach "$main"
            else
                repository_git worktree add --quiet --detach "$worktree" "$main"
            fi || fail "cannot check out main in $worktree"
            CAGENTS_SHIP_RELAUNCHED=1 exec "$worktree/scripts/release" "${ARGUMENTS[@]}"
        fi
    fi
    require_current_tooling
}

# Why the newest candidates that main got after CHOSEN, or at all when that is
# empty, are not taken. Those of a tagged version count only by name.
print_passed_over() {
    local rows=$1 verdicts=$2 chosen=$3 sha state reason version shown=0
    while IFS=$'\t' read -r sha state reason; do
        [[ $sha =~ ^[0-9a-f]{40}$ ]] || continue
        repository_git merge-base --is-ancestor "$sha" "$MAIN" 2>/dev/null || continue
        if [[ -n $chosen ]] && repository_git merge-base --is-ancestor "$sha" "$chosen"; then continue; fi
        version=$(version_at "$sha" 2>/dev/null) || continue
        if [[ -z $COMMIT ]] && grep -q "[[:space:]]refs/tags/v$version\$" <<< "$RELEASE_TAGS"; then continue; fi
        case $state in
            false) ;;
            *)
                case $(jq -r --arg sha "$sha" '.verdicts[$sha]' <<< "$verdicts") in
                    true)
                        reason=$(awk -F '\t' -v sha="$sha" '$1 == sha {print $3}' <<< "$STANDINGS")
                        if [[ -z $reason ]]; then
                            reason="its version, $version, is tagged already"
                        elif [[ $version != "$VERSION" ]]; then
                            reason="it still declares $version"
                        elif [[ $(standing_of "$sha") == none ]]; then
                            reason+=" (--commit $sha has that done first)"
                        fi ;;
                    false) reason='its tests failed' ;;
                    *)
                        reason='its tests have not finished'
                        case $(actions test-progress "$sha" 2>/dev/null | cut -f 2) in
                            # GitHub tests a waiting commit only if no newer one lands first.
                            none) reason='GitHub did not test it, since a newer commit came before its turn' ;;
                            broken) reason='it does not compile or has a lint error' ;;
                            failed) reason='its tests failed or could not run' ;;
                        esac
                        BUILD=''
                        read_check "$sha"
                        [[ $CHECK != failed ]] || reason="it does not compile or has a lint error ($CHECK_TEXT)"
                        ;;
                esac
                ;;
        esac
        printf 'Not taken: %s, as %s.\n' "$(repository_git log -1 --format='%h %s' "$sha")" "$reason"
        (((shown += 1) < 5)) || break
    done <<< "$rows"
}

# The commits whose files GitHub is building, as "SHA URL".
being_built() {
    gh run list -R "$GITHUB_REPOSITORY" --workflow release.yml --branch main --event workflow_dispatch --limit 20 \
        --json status,displayTitle,url | jq -r '.[] | select(.status != "completed" and .status != "pending")
            | (.displayTitle | capture("^Qualify (?<sha>[0-9a-f]{40})$").sha) + " " + .url'
}

print_being_built() {
    local runs sha url
    runs=$(being_built) || return 0
    while read -r sha url; do
        [[ -n $sha ]] || continue
        printf 'Being built: %s (%s)\n' "$(repository_git log -1 --format='%h %s' "$sha" 2>/dev/null || echo "$sha")" "$url"
    done <<< "$runs"
}

# The commit of main's version that is likely ready first, for when none is yet:
# the newest being built whose tests passed, or run; else the newest whose tests
# passed, or run. One that waits for its turn may lose it to a newer commit, and
# one whose build failed, or that GitHub would refuse to build, never gets ready.
# Nor does one whose rehearsal failed. Prints nothing without one.
soonest_ready() {
    local built progress ranked sha
    local -a candidates=()
    built=$(being_built | cut -d ' ' -f 1) || return 1
    while read -r sha; do
        [[ $(version_at "$sha" 2>/dev/null) == "$VERSION" ]] || break
        [[ $(standing_of "$sha") != failed ]] || continue
        grep -qx "$sha" <<< "$built" || builds_as_main "$sha" || continue
        candidates+=("$sha")
    done < <(repository_git rev-list --first-parent -n "$SHIP_CANDIDATES" "$MAIN")
    ((${#candidates[@]} > 0)) || return 0
    progress=$(actions test-progress "${candidates[@]}") || return 1
    ranked=$(awk -F '\t' -v built="${built//$'\n'/ }" '
        BEGIN { split(built, shas, " "); for (i in shas) building[shas[i]] = 1 }
        $2 == "passed" || $2 == "testing" {
            print ($1 in building ? 0 : 2) + ($2 == "testing") "\t" $1
        }' <<< "$progress" | sort -s -n -k1,1 | cut -f 2)
    while read -r sha; do
        [[ -n $sha ]] || continue
        read_build "$sha" || return 1
        [[ $BUILD != failed ]] || continue
        read_check "$sha"
        if [[ $CHECK == failed ]]; then
            printf 'Not taken: %s, as it does not compile or has a lint error (%s).\n' \
                "$(repository_git log -1 --format='%h %s' "$sha")" "$CHECK_TEXT" >&2
            continue
        fi
        printf '%s\n' "$sha"
        return 0
    done <<< "$ranked"
}

# Whether GitHub builds SHA: only by the release workflow that main has now.
builds_as_main() {
    repository_git diff --quiet "$1" "$MAIN" -- .github/workflows/release.yml .github/workflows/release-macos.yml
}

actions() {
    CAGENTS_RELEASE_GITHUB_REPOSITORY=$GITHUB_REPOSITORY "$ROOT_DIR/scripts/release-actions" "$@"
}

run_url() {
    printf 'https://github.com/%s/actions/runs/%s' "$GITHUB_REPOSITORY" "$1"
}

# Sets BUILD, BUILD_RUN and BUILD_DETAIL to how far GitHub is with SHA's files.
read_build() {
    local row
    row=$(actions build-progress "$1") || return 1
    IFS=$'\t' read -r BUILD BUILD_RUN BUILD_DETAIL <<< "$row"
}

# Sets CHECK and what goes with it to what main's sentinel found of SHA. A complete
# build has proved more than that. An answer that cannot be read is as good as
# none, as nothing waits for one.
read_check() {
    local row
    if [[ $BUILD == complete ]]; then CHECK=''; return 0; fi
    row=$(actions build-check "$1" 2>/dev/null) || row=$'none\t-\t-\t-'
    IFS=$'\t' read -r CHECK CHECK_COMMIT CHECK_URL CHECK_TEXT <<< "$row"
    [[ $CHECK_URL != - ]] || CHECK_URL=https://github.com/$GITHUB_REPOSITORY/commit/$CHECK_COMMIT
}

# What to know of a commit that main's sentinel has not found to compile.
print_check() {
    case $CHECK in
        none) printf 'Main'\''s sentinel has not said yet whether it compiles. Nothing waits for that, and ship stops if it does not.\n' ;;
        suspect)
            printf 'It may not compile: %s, the last commit before it that main'\''s sentinel checked, does not (%s): %s. Unless a later commit repaired that, ship will stop.\n' \
                "$(repository_git log -1 --format='%h %s' "$CHECK_COMMIT")" "$CHECK_TEXT" "$CHECK_URL" ;;
    esac
}

# Sets TESTS and TESTS_URL to how SHA's tests stand, and the above. Those that
# passed are not asked about again.
read_progress() {
    local row
    if [[ $TESTS != passed ]]; then
        row=$(actions test-progress "$1") || return 1
        IFS=$'\t' read -r _ TESTS TESTS_URL <<< "$row"
        [[ $TESTS_URL != - ]] || TESTS_URL=https://github.com/$GITHUB_REPOSITORY/actions/workflows/rust.yml
        # An older commit may be past the runs that were read. Going through all is
        # slow, and once tells.
        if [[ $TESTS == passed || ( $TESTS == none && $OLDER_TESTS_READ == false ) ]]; then
            row=$(tested_commits "$1") || { TESTS=; return 1; }
            OLDER_TESTS_READ=true
            case $(jq -r --arg sha "$1" '.verdicts[$sha]' <<< "$row") in
                true) TESTS=passed ;;
                false) TESTS=failed ;;
                *) TESTS=none ;;
            esac
        fi
    fi
    read_build "$1" || return 1
    [[ $CHECK == passed ]] || read_check "$1"
}

# Ends ship if SHA cannot become ready.
require_progress() {
    if [[ $TESTS == broken ]]; then
        fail "$1 cannot be released, as it does not compile or has a lint error: $TESTS_URL. Release a commit with the repair: scripts/release ship"
    elif [[ $CHECK == failed ]]; then
        fail "$1 cannot be released, as main's sentinel found that it does not compile or has a lint error ($CHECK_TEXT): $CHECK_URL. Release a commit with the repair: scripts/release ship. If the cause is not in the code, a complete build counts instead: gh workflow run release.yml -R $GITHUB_REPOSITORY --ref main -f commit=$1 -f verify_macos=true, and once that has ended, run ship again"
    elif [[ $TESTS == failed ]]; then
        fail "$1 cannot be released, as its tests failed or could not run: $TESTS_URL. Release a commit with the repair. If that was only by chance, have GitHub run them again once that run has ended (gh run rerun ID --failed), then: scripts/release ship --commit $1"
    elif [[ $BUILD == failed && $BUILD_DETAIL == https://* ]]; then
        fail "$1 cannot be released, as it does not compile for Apple Silicon: $BUILD_DETAIL. Release a commit with the repair: scripts/release ship. If the cause is not in the code, start another build, then run ship again: gh workflow run release.yml -R $GITHUB_REPOSITORY --ref main -f commit=$1 -f verify_macos=true"
    elif [[ $BUILD == failed ]]; then
        fail "GitHub could not build $1: $(run_url "$BUILD_RUN"). If the cause is not in the commit, start another build, then run ship again: gh workflow run release.yml -R $GITHUB_REPOSITORY --ref main -f commit=$1 -f verify_macos=true"
    fi
}

# Whether ship has to start a build, as none is going. An automatic one that
# waits can lose its turn to a newer commit; one that a person started cannot.
needs_build() {
    [[ $BUILD == none || $BUILD == ended || ( $BUILD == waiting && $BUILD_DETAIL == automatic ) ]]
}

# What SHA still waits for, one per line; nothing once it is ready.
print_missing() {
    case $TESTS in
        passed) ;;
        testing) printf 'its tests, which are running (%s)\n' "$TESTS_URL" ;;
        compiling) printf 'its tests, which have not started while it compiles, and never do if a newer commit takes its turn (%s)\n' "$TESTS_URL" ;;
        waiting) printf 'its tests, which wait for those of another commit (%s)\n' "$TESTS_URL" ;;
        *) printf 'its tests, which GitHub has not started\n' ;;
    esac
    case $BUILD in
        complete) ;;
        building)
            if [[ $BUILD_DETAIL == linux ]]; then
                printf 'its files for Apple Silicon and updates (%s)\n' "$(run_url "$BUILD_RUN")"
            else
                printf 'its files (%s)\n' "$(run_url "$BUILD_RUN")"
            fi ;;
        waiting)
            if needs_build; then
                printf 'its files, which GitHub is not building yet\n'
            else
                printf 'its files, whose build waits for its turn (%s)\n' "$(run_url "$BUILD_RUN")"
            fi ;;
        *) printf 'its files, which GitHub is not building yet\n' ;;
    esac
}

# main's newest runs of WORKFLOW that build a commit, newest first, as
# tab-separated `RUN STATUS STARTER COMMIT QUALIFICATION`: STARTER is `Bot` for
# those no person started, and QUALIFICATION the run a Mac run works for, or `-`.
build_runs() {
    gh api --method GET "repos/$GITHUB_REPOSITORY/actions/workflows/$1/runs" \
        -f branch=main -f event=workflow_dispatch -F per_page=50 2>/dev/null \
        | jq -r '[(.workflow_runs // [])[]
            | . + ((.display_title // "") | capture("^(Qualify|Apple Silicon) (?<sha>[0-9a-f]{40})( for run (?<of>[0-9]+))?$")
                // {sha: null, of: null})
            | .sha //= (if .display_title == "Release" then .head_sha else null end)
            | select((.sha // "") | test("^[0-9a-f]{40}$"))]
            | sort_by(.id) | reverse | .[]
            | [.id, .status, .triggering_actor.type // "-", .sha, .of // "-"] | @tsv' 2>/dev/null
}

# The Mac run that works for qualification RUN, of the rows of MACS, as `RUN STATUS`.
mac_run_of() {
    awk -F '\t' -v of="$1" '$5 == of { print $1 "\t" $2; exit }' <<< "$2"
}

# Best-effort cancels qualification RUN and its Mac run, of the rows of MACS.
cancel_build() {
    local mac status
    gh run cancel "$1" -R "$GITHUB_REPOSITORY" >/dev/null 2>&1 || return 1
    IFS=$'\t' read -r mac status < <(mac_run_of "$1" "$2")
    [[ -z $mac || $status == completed ]] || gh run cancel "$mac" -R "$GITHUB_REPOSITORY" >/dev/null 2>&1 || :
}

# The automatic builds, of the rows of RUNS, that would take GitHub's Macs from
# that of SHA, as `RUN STATUS COMMIT`: of the commits SHA contains, and of any that
# wait for their turn. One whose Mac build, of the rows of MACS, has ended holds none.
rival_builds() {
    local sha=$1 runs=$2 macs=$3 id status starter commit
    while IFS=$'\t' read -r id status starter commit _; do
        [[ -n $id && $status != completed && $starter == Bot && $commit != "$sha" ]] || continue
        [[ $status == pending ]] || repository_git merge-base --is-ancestor "$commit" "$sha" 2>/dev/null || continue
        [[ $(mac_run_of "$id" "$macs") != *$'\tcompleted' ]] || continue
        printf '%s\t%s\t%s\n' "$id" "$status" "$commit"
    done <<< "$runs"
}

# Names the automatic builds at work that building SHA would cancel, for a person
# to decide: GitHub does not show whether a ship waits for one. None waits for a
# build that has yet to have its turn.
name_displaced() {
    local sha=$1 runs macs id status commit said=false
    DISPLACED=''
    [[ $SHIP_READY == false ]] && needs_build || return 0
    runs=$(build_runs release.yml) && macs=$(build_runs release-macos.yml) || return 0
    while IFS=$'\t' read -r id status commit; do
        [[ -n $id && $status != pending ]] || continue
        [[ $said == true ]] || printf 'Its build needs the Macs of these automatic builds, which are cancelled. Another ship may be waiting for one; to release that commit instead, name it:\n'
        said=true
        printf '  --commit %s (%s): %s\n' "$commit" "$(repository_git log -1 --format=%s "$commit")" "$(run_url "$id")"
        DISPLACED+=" $id "
    done < <(rival_builds "$sha" "$runs" "$macs")
    [[ $said == false ]] || printf '\n'
}

# Best-effort cancels those, and the automatic builds that wait for their turn.
make_way_for() {
    local runs macs id status commit
    runs=$(build_runs release.yml) && macs=$(build_runs release-macos.yml) || return 0
    # The newest first, or one that waits would start as soon as another ends.
    while IFS=$'\t' read -r id status commit; do
        [[ -n $id ]] && [[ $status == pending || $DISPLACED == *" $id "* ]] || continue
        cancel_build "$id" "$macs" || continue
        printf 'Cancelled the build of %s, which would hold the Macs it needs: %s\n' \
            "$(repository_git log -1 --format='%h %s' "$commit" 2>/dev/null || echo "$commit")" "$(run_url "$id")"
    done < <(rival_builds "$1" "$runs" "$macs")
}

# Has GitHub build SHA, in a run that waits for no other and that none replaces.
start_build() {
    local sha=$1 before=$BUILD_RUN replaced='' tries
    # release-actions refuses it there, too.
    builds_as_main "$sha" \
        || fail "main's release workflow has changed since $sha, so GitHub cannot build that any more; release a newer commit"
    [[ $BUILD != waiting ]] || replaced=$BUILD_RUN
    gh workflow run release.yml -R "$GITHUB_REPOSITORY" --ref main -f "commit=$sha" -f verify_macos=true >/dev/null \
        || fail "cannot start building $sha on GitHub; run $AGAIN again to go on"
    # It would build the same again once its turn came.
    [[ -z $replaced ]] || gh run cancel "$replaced" -R "$GITHUB_REPOSITORY" >/dev/null 2>&1 || :
    make_way_for "$sha"
    for ((tries = 0; tries < SHIP_POLL_LIMIT; tries++)); do
        sleep "$SHIP_POLL_SECONDS"
        if read_build "$sha" && [[ $BUILD_RUN != "$before" && $BUILD_RUN != - ]]; then
            printf 'Started building it.\n'
            return 0
        fi
    done
    fail "GitHub does not show the build of $sha it was asked for: https://github.com/$GITHUB_REPOSITORY/actions/workflows/release.yml. Run $AGAIN again to go on"
}

# Waits until SHA has passed its tests and its files are complete, having GitHub
# build those that nothing builds.
await_ready() {
    local sha=$1 failures=0 absent=0 builds=0 own='' said='' checked=$CHECK missing asked=false macs mac status
    while :; do
        if read_progress "$sha"; then
            failures=0
            # Its files are of no use then. Tests that failed may have by chance.
            if [[ ( $TESTS == broken || $CHECK == failed ) && -n $own && $BUILD_RUN == "$own" && $BUILD == building ]] \
                && cancel_build "$own" "$(build_runs release-macos.yml)"; then
                printf 'Cancelled the build of it: %s\n' "$(run_url "$own")"
            fi
            # Only its Macs: the run itself then fails, and says why.
            if [[ $BUILD == failed && $BUILD_DETAIL == https://* ]]; then
                macs=$(build_runs release-macos.yml)
                IFS=$'\t' read -r mac status < <(mac_run_of "$BUILD_RUN" "$macs")
                [[ -z $mac || $status == completed ]] || gh run cancel "$mac" -R "$GITHUB_REPOSITORY" >/dev/null 2>&1 || :
            fi
            require_progress "$sha"
            [[ $CHECK == "$checked" ]] || print_check
            checked=$CHECK
            # GitHub takes a moment to list a run after what it follows.
            if [[ $TESTS != none ]]; then
                absent=0
            elif (((absent += 1) >= SHIP_POLL_LIMIT / 4)); then
                fail "GitHub does not test $sha: a newer commit of main came before its turn. Release one that has it: scripts/release ship"
            fi
            if needs_build && [[ $BUILD != waiting || $BUILD_RUN != "$own" ]]; then
                (((builds += 1) <= SHIP_BUILDS)) \
                    || fail "$SHIP_BUILDS builds of $sha got no Mac, broke off or were cancelled, the last in $(run_url "$BUILD_RUN"). Run $AGAIN again to have it try more"
                [[ $BUILD != ended ]] || printf 'A build of it got no Mac, broke off or was cancelled: %s\n' "$(run_url "$BUILD_RUN")"
                require_unreleased
                start_build "$sha"
                own=$BUILD_RUN
                continue
            fi
            # The rehearsal needs only the files for Linux, and can go on meanwhile.
            if [[ $asked == false && ( $BUILD == complete || $BUILD_DETAIL == linux ) && -e $REHEARSAL ]]; then
                asked=true
                "$REHEARSAL" ask "$sha" >/dev/null 2>&1 || :
            fi
            missing=$(print_missing)
            [[ -n $missing ]] || break
            [[ $missing == "$said" ]] || printf 'Waiting for %s.\n' "${missing//$'\n'/, and }"
            said=$missing
        elif (((failures += 1) >= SHIP_POLL_LIMIT)); then
            fail "cannot read on GitHub how far $sha is; run $AGAIN again to go on"
        fi
        sleep "$SHIP_WAIT_SECONDS"
    done
    step 'GitHub has tested and built it'
}

# Another computer may have released the version while this one waited, and main
# may have changed its release workflow.
require_unreleased() {
    local pushed
    read_origin
    pushed=$(pushed_commit) || exit 1
    [[ -z $pushed ]] || fail "$TAG was released meanwhile, from $pushed; to go on with that: scripts/release ship"
}

# Refuses before a person agrees and GitHub builds for an hour if the update to
# SHA could not be rehearsed then.
require_rehearsals() {
    [[ -e $REHEARSAL ]] || return 0
    "$REHEARSAL" ready "$1" || fail "the update to $1 cannot be rehearsed, and $TAG is not released without that; once it can, run $AGAIN again"
}

# Waits until the update to SHA was rehearsed, which it asks for if nobody has.
await_rehearsal() {
    local sha=$1 archive digest
    if [[ ! -e $REHEARSAL ]]; then
        printf 'No rehearsal of the update to it was looked for: main has none to run yet.\n'
        return 0
    fi
    archive=cagents-$VERSION-x86_64-unknown-linux-gnu.tar.gz
    read_build "$sha" && [[ $BUILD == complete ]] || fail "cannot read the files of $sha on GitHub; run $AGAIN again to go on"
    scratch_directory
    rm -rf -- "$SHIP_DIR/metadata"
    gh run download "$BUILD_RUN" -R "$GITHUB_REPOSITORY" -n "qualified-release-metadata-$BUILD_DETAIL" -D "$SHIP_DIR/metadata" >/dev/null \
        && digest=$(jq -er --arg name "$archive" '.assets[$name].sha256' "$SHIP_DIR/metadata/release-metadata.json") \
        || fail "cannot read the digest of $archive in $(run_url "$BUILD_RUN"); run $AGAIN again to go on"
    require_rehearsal "$sha" "$digest" 'Release a commit with the repair: scripts/release ship'
}

# The same for the files of TAG's draft. They are those of the qualification that
# was newest when they were signed, and a tag pushed by hand had none looked for.
await_draft_rehearsal() {
    local digest
    [[ -e $REHEARSAL ]] || return 0
    digest=$(gh release view "$TAG" -R "$GITHUB_REPOSITORY" --json assets --jq '
        .assets[] | select(.name == "cagents-'"$VERSION"'-x86_64-unknown-linux-gnu.tar.gz") | .digest // "" | ltrimstr("sha256:")') || digest=
    [[ $digest =~ ^[0-9a-f]{64}$ ]] || fail "cannot read the digest of the Linux archive in the draft of $TAG; run $AGAIN again to go on"
    require_rehearsal "$1" "$digest" "Give $TAG up, and ship releases the next version: scripts/release abandon $VERSION --reason TEXT"
}

# Waits until the update to the Linux archive DIGEST of SHA was rehearsed. INSTEAD
# is what to do once it failed.
require_rehearsal() {
    local sha=$1 digest=$2 instead=$3 reason status once='' failures=0 looks=0 ended=0 asked=false said=''
    while :; do
        status=0
        reason=$("$REHEARSAL" require "$sha" --bundle "$digest" 2>&1) || status=$?
        case $status in
            0)
                # It counts as a pass, and whoever releases it should know.
                if [[ $reason =~ \;\ untimed\ ([0-9]+)\ ms ]]; then
                    once="; one wait took ${BASH_REMATCH[1]} ms, which is too long, but others' work on the build host can explain it"
                elif [[ $reason == *'; untimed'* ]]; then  # recorded before the time was part of it
                    once="; how long people wait was not measured, as the build host was too busy"
                fi
                [[ $reason != *'; failed once: '* ]] || once+="; failed once: ${reason##*; failed once: }"
                step "The update to it was rehearsed$once"
                return 0
                ;;
            1) fail "$TAG is not released, as rehearsing the update to $sha failed: ${reason%.}. $instead" ;;
            3)
                failures=0
                (((looks += 1) <= SHIP_REHEARSAL_LOOKS)) \
                    || fail "nobody could say in $((SHIP_REHEARSAL_LOOKS * SHIP_WAIT_SECONDS / 60)) minutes whether the update to $sha works: ${reason%.}. Look at \`journalctl --user -u cagents-release-rehearsal\` on fw16, then run $AGAIN again to go on"
                if [[ $asked == false ]]; then
                    "$REHEARSAL" ask "$sha" --bundle "$digest" >/dev/null || fail "the update to $sha cannot be rehearsed; once it can, run $AGAIN again to go on"
                    asked=true
                    # One already going on may be of another bundle, and ends before the one just asked for.
                    [[ $reason != *'its rehearsal is going on'* ]] || ended=-1
                elif [[ $said == *'its rehearsal is going on'* && $reason == *'another bundle of it was rehearsed'* ]]; then
                    (((ended += 1) <= 0)) \
                        || fail "$TAG is not released, as the rehearsal it asked for has ended without a verdict on the Linux archive $digest: ${reason%.}. Look at \`journalctl --user -u cagents-release-rehearsal\` on fw16, then run $AGAIN again to go on"
                fi
                [[ $reason == "$said" ]] || printf 'Waiting for the rehearsal of the update: %s.\n' "${reason%.}"
                said=$reason
                ;;
            *) (((failures += 1) < SHIP_POLL_LIMIT)) || fail "cannot tell whether the update to $sha was rehearsed: $reason. Run $AGAIN again to go on" ;;
        esac
        sleep "$SHIP_WAIT_SECONDS"
    done
}

# How the rehearsal of SHA stands, if STANDINGS has it.
standing_of() {
    awk -F '\t' -v sha="$1" '$1 == sha {print $2}' <<< "$STANDINGS"
}

# The commit to release of the SHAs given, which are complete, as "SHA BEHIND":
# the newest whose rehearsal passed, so that nothing is left to wait for; else the
# newest that has yet to be rehearsed; else the newest whose rehearsal gave up, which
# needs somebody to look. One of another version than main's is for none.
newest_rehearsed() {
    local verdicts=$1 released=$2 sha passed='' open='' unknown=''
    shift 2
    for sha in "$@"; do
        [[ $(version_at "$sha" 2>/dev/null) == "$VERSION" ]] || continue
        case $(standing_of "$sha") in
            passed) passed+="$sha"$'\ttrue\n' ;;
            failed) ;;
            unknown) unknown+="$sha"$'\ttrue\n' ;;
            *) open+="$sha"$'\ttrue\n' ;;
        esac
    done
    newest_qualified_actions "$passed" "$verdicts" "$released" || newest_qualified_actions "$open" "$verdicts" "$released" \
        || newest_qualified_actions "$unknown" "$verdicts" "$released"
}

# Sets SHIP_SHA to the commit to release: COMMIT, or of main's commits whose
# tests passed and whose files for Linux, Apple Silicon and updates are complete,
# the one newest_rehearsed names. If there is none, it is the one that will likely
# be first, and SHIP_READY false.
choose_shipped() {
    local rows verdicts released selected behind older declared only=
    local -a complete=()
    [[ -z $COMMIT ]] || only=$(commit_on_main "$COMMIT") || exit 1
    rows=$(CAGENTS_RELEASE_GITHUB_REPOSITORY=$GITHUB_REPOSITORY \
        "$ROOT_DIR/scripts/release-actions" qualified-commits ${only:+"$only"}) \
        || fail 'cannot read what GitHub Actions has built of main'
    mapfile -t complete < <(awk -F '\t' '$2 == "true" {print $1}' <<< "$rows")
    verdicts='{"verdicts": {}}'
    ((${#complete[@]} == 0)) || verdicts=$(tested_commits "${complete[@]}") || fail 'cannot read which commits passed their tests'
    released=$(sed -n 's#.*refs/tags/v##p' <<< "$RELEASE_TAGS" | jq -R . | jq -sc .)
    STANDINGS=''
    if [[ -z $only && -e $REHEARSAL ]] && ((${#complete[@]} > 0)); then
        STANDINGS=$("$REHEARSAL" standings "${complete[@]}") || fail 'cannot read which updates were rehearsed'
    fi
    SHIP_READY=true
    if [[ -n $STANDINGS ]]; then
        selected=$(newest_rehearsed "$verdicts" "$released" "${complete[@]}") || selected=
    else
        selected=$(newest_qualified_actions "$(printf '%s\ttrue\n' "${complete[@]}")" "$verdicts" "$released") || selected=
    fi
    if [[ -z $selected ]]; then
        SHIP_READY=false
        print_passed_over "$rows" "$verdicts" ''
        print_being_built
        selected=$only
        [[ -n $selected ]] || selected=$(soonest_ready) || fail 'cannot read which commits of main are tested and built'
        [[ -n $selected ]] || fail "no commit of main can be released yet, and none is being tested. Run ship again once one is, or name the one to wait for: $AGAIN --commit SHA"
        selected+=" $(repository_git rev-list --count --first-parent "$selected..$MAIN")"
    fi
    read -r SHIP_SHA behind _ <<< "$selected"
    declared=$VERSION
    VERSION=$(version_at "$SHIP_SHA") || exit 1
    TAG=v$VERSION
    # Main's own version is where a ship that was interrupted looks.
    if [[ $VERSION != "$declared" ]]; then
        [[ $SHIP_READY == true ]] || fail "$SHIP_SHA declares $VERSION, but main declares $declared: release a newer commit"
        print_being_built
        fail "$SHIP_SHA is the newest commit that can be released, and still declares $VERSION, but main declares $declared: run ship again once a commit with that version is complete"
    fi
    printf '%s would be %s\n' "$TAG" "$(repository_git log -1 --format='%H (%s)' "$SHIP_SHA")"
    if ((behind > 0)); then
        older=$(($(repository_git log -1 --format=%ct "$MAIN") - $(repository_git log -1 --format=%ct "$SHIP_SHA")))
        printf 'It is %s commit(s) and %s behind main and leaves out:\n' "$behind" "$(age "$older")"
        repository_git log --oneline --first-parent -20 "$SHIP_SHA..$MAIN" | sed 's/^/  /'
        ((behind <= 20)) || printf '  and %s older\n' $((behind - 20))
    fi
    if [[ $SHIP_READY == false ]]; then
        read_progress "$SHIP_SHA" || fail "cannot read on GitHub how far $SHIP_SHA is"
        require_progress "$SHIP_SHA"
        printf 'It still needs:\n'
        print_missing | sed 's/^/  /'
        print_check
    elif [[ -z $only ]]; then
        print_passed_over "$rows" "$verdicts" "$SHIP_SHA"
    fi
}

# Main's curated summary of TAG at the commit $1, or nothing.
summary_at() {
    repository_git show "$1:website/releases.json" 2>/dev/null \
        | jq -c --arg tag "$TAG" '.[] | select(.tag == $tag)' 2>/dev/null || :
}

# A summary written on main after SHA can name what SHA leaves out: shows that
# beside it.
print_summary_left_out() {
    local left_out
    [[ $(summary_at "$1") != "$(summary_at "$MAIN")" ]] || return 0
    left_out=$("$ROOT_DIR/scripts/release-metadata" notes --repository "$ROOT_DIR" --from "$1" --to "$MAIN") || exit 1
    [[ -n $left_out ]] || return 0
    printf 'That summary was written on main after this commit. Check that it names nothing the commit leaves out:\n\n'
    sed 's/^./  &/' <<< "$left_out"
    printf '\n'
}

# What people will read about SHA before they update, without Markdown's escapes.
print_shipped_notes() {
    local notes summary changes summaries where='on main'
    choose_notes_since
    summaries=$(signed_summaries "$1")
    [[ $summaries == "$MAIN" ]] || where='at that commit'
    notes=$(cut_notes "$1" "$summaries") || exit 1
    [[ $NOTES_SINCE == none ]] || printf '\nIts notes start after %s, the newest release that everybody is offered.\n' "$NOTES_SINCE"
    if grep -qx '## Every change' <<< "$notes"; then
        summary=$(sed -e '/^## Every change$/,$d' -e 's/\\\([[:punct:]]\)/\1/g' -e 's/^./  &/' <<< "$notes")
        changes=$(sed '1,/^## Every change$/d' <<< "$notes" | grep -c '^- ' || :)
        printf '\nIts notes, over the list of its %s changes:\n\n%s\n\n' "$changes" "$summary"
        [[ $summary == *"#$TAG)"* ]] \
            || printf 'website/releases.json %s has no summary of %s itself.\n\n' "$where" "$TAG"
    else
        printf '\nwebsite/releases.json %s has no summary of %s, so people see only the list of its %s changes.\n\n' \
            "$where" "$TAG" "$(grep -c '^- ' <<< "$notes" || :)"
    fi
    [[ $where == 'on main' ]] \
        || printf 'A summary corrected on main since does not reach these notes: the release workflow of that commit takes its own.\n\n'
    [[ $summaries == "$1" ]] || print_summary_left_out "$1"
}

# Best-effort cancels queued or running qualification runs on main whose commit
# still declares VERSION, now that TAG owns VERSION. Never touches runs whose
# commit declares another version or cannot be read locally.
cancel_tagged_qualifications() {
    local workflow runs id status sha
    # Each has its Macs in a run of their own, which would go on without it.
    for workflow in release.yml release-macos.yml; do
        runs=$(build_runs "$workflow") || continue
        while IFS=$'\t' read -r id status _ sha _; do
            [[ -n $id && $status != completed && $(version_at "$sha" 2>/dev/null) == "$VERSION" ]] || continue
            gh run cancel "$id" -R "$GITHUB_REPOSITORY" >/dev/null 2>&1 || :
        done <<< "$runs"
    done
}

# Has a person agree to all that follows, before any of the waiting.
confirm_shipped() {
    local answer
    if [[ $YES == false ]]; then
        [[ $SHIP_READY == true ]] || printf 'It is tagged once it has all it needs. '
        printf 'Its tag cannot be moved. It becomes a nightly, and once two fresh machines updated to it, those who get nightlies are offered it.\n'
        read -r -p "Type $VERSION to release it: " answer || :
        [[ $answer == "$VERSION" ]] || fail 'nothing released'
    fi
    STEP_STARTED=$SECONDS
}

# Tags the chosen commit and pushes the tag, which starts the workflow that
# signs its files.
start_shipped() {
    local sha=$1
    require_signable_notes "$sha"
    tag_commit "$sha"
    require_admission "$sha"
    record_fw16_tests "$sha"
    repository_git push --quiet origin "refs/tags/$TAG" || fail "cannot push $TAG to origin"
    cancel_tagged_qualifications
    step "Tagged $TAG"
}

# The newest run of WORKFLOW on BRANCH that EVENT started, named TITLE if that is
# given, as "ID ATTEMPT STATUS URL"; nothing without one.
newest_run() {
    gh run list -R "$GITHUB_REPOSITORY" --workflow "$1" --branch "$2" --event "$3" --limit 50 \
        --json databaseId,attempt,status,url,displayTitle \
        | jq -r --arg title "$4" 'map(select($title == "" or .displayTitle == $title))
            | select(length > 0) | max_by(.databaseId) | "\(.databaseId) \(.attempt) \(.status) \(.url)"'
}

# Waits until that run has ended, and sets RUN_ID, RUN_ATTEMPT and RUN_URL. Fails
# if GitHub starts none, or none but AFTER, an "ID ATTEMPT" that ended before.
await_run() {
    local workflow=$1 branch=$2 event=$3 title=$4 after=$5 row status shown='' missing=0 failures=0
    while :; do
        if row=$(newest_run "$workflow" "$branch" "$event" "$title"); then
            failures=0
            read -r RUN_ID RUN_ATTEMPT status RUN_URL <<< "$row"
            if [[ -n $row && "$RUN_ID $RUN_ATTEMPT" != "$after" ]]; then
                [[ $status != completed ]] || return 0
                [[ -n $shown ]] || printf '  %s\n' "$RUN_URL"
                shown=true
            elif (((missing += 1) >= SHIP_POLL_LIMIT)); then
                return 1
            fi
        elif (((failures += 1) >= SHIP_POLL_LIMIT)); then
            fail "cannot read the runs of $workflow on GitHub; run ship again to go on"
        fi
        sleep "$SHIP_POLL_SECONDS"
    done
}

# Sets DRAFT_REASON to why the draft is not ready, if it is not, asking again
# while GitHub does not answer.
read_draft() {
    local failures=0
    while DRAFT_REASON=$(draft_not_ready); [[ $DRAFT_REASON == 'cannot read '* ]]; do
        (((failures += 1) < SHIP_POLL_LIMIT)) || fail "$DRAFT_REASON; run ship again to go on"
        sleep "$SHIP_POLL_SECONDS"
    done
}

# Runs the jobs of the tag's run RUN_ID again. While what it signed is kept, only
# those that failed: signing again would take the summary main has by then, and
# a draft made of the first notes is refused with others. But they publish the
# complete bundle of SHA that was the newest at the signing, so all jobs run if
# that is gone, and none if there is no other either.
rerun_release() {
    local signed bundle
    local -a only=()
    signed=$(gh api --method GET "repos/$GITHUB_REPOSITORY/actions/runs/$RUN_ID/artifacts" -F per_page=100 \
        | jq -e '[.artifacts[] | select((.name | startswith("signed-release-")) and .expired == false) | .id] | max // 0') || return
    if ((signed > 0)); then
        bundle=$(CAGENTS_RELEASE_GITHUB_REPOSITORY=$GITHUB_REPOSITORY GITHUB_OUTPUT=/dev/stdout \
            "$ROOT_DIR/scripts/release-actions" complete-bundle "$1" | sed -n 's/^artifact_id=//p') || return
        # GitHub numbers artifacts in the order they were made.
        ((bundle > signed)) || only=(--failed)
    fi
    gh run rerun "$RUN_ID" "${only[@]}" -R "$GITHUB_REPOSITORY" >/dev/null
}

# Waits for the workflow's signed draft of SHA, whose jobs it runs again once,
# and publishes it as a nightly, which nobody is offered until its canaries passed.
ship_draft() {
    local digest
    local -a run=(release.yml "$TAG" push '')
    await_run "${run[@]}" '' \
        || fail "GitHub has started no release workflow run for $TAG: https://github.com/$GITHUB_REPOSITORY/actions/workflows/release.yml"
    read_draft
    if [[ -n $DRAFT_REASON ]]; then
        rerun_release "$1" || fail "$DRAFT_REASON"
        printf 'Running the release workflow again.\n'
        await_run "${run[@]}" "$RUN_ID $RUN_ATTEMPT" || fail "$DRAFT_REASON"
        read_draft
        [[ -z $DRAFT_REASON ]] || fail "$DRAFT_REASON. If publishing refused a draft of other notes, delete that unpublished draft on GitHub and run ship again. If the fault is in $TAG itself, give it up, and ship releases the next version: scripts/release abandon $VERSION --reason TEXT"
    fi
    step "Signed $TAG and left it as a draft"
    await_draft_rehearsal "$1"
    digest=$(published_metadata) || exit 1
    summaries_arguments
    "$ROOT_DIR/scripts/publish-release" --version "$VERSION" --promote "$digest" --summaries "$SUMMARIES_FILE" >/dev/null \
        || fail "$TAG is not published; once the cause is fixed, run ship again"
    step "Published $TAG as a nightly, which nobody is offered yet"
}

# What FILE says the canaries of the metadata DIGEST showed: passed, failed, or
# unfinished, which says nothing about the release. So does a file about another
# build of the version, or about none, as from before it was published, and one
# about updates from another version than CANARY_FROM.
canary_outcome() {
    [[ -f $1 ]] || { echo unfinished; return 0; }
    jq -rs --arg version "$VERSION" --arg digest "$2" --arg from "$CANARY_FROM" '
        if length != 1 or (.[0] | (type != "object") or .version != $version or .metadata_sha256 != $digest) then "unfinished"
        else (try [.[0].canaries[] | {platform, from_version, to_this, from_this}] catch []) as $canaries
            | if any($canaries[]; .from_version == $from and (.to_this == "failed" or .from_this == "failed")) then "failed"
            elif ([$canaries[].platform] | sort) == ["aarch64-apple-darwin", "x86_64-unknown-linux-gnu"]
                and all($canaries[]; .from_version == $from and .to_this == "passed" and (.from_this | IN("passed", "not run"))) then "passed"
            else "unfinished" end
        end' "$1" 2>/dev/null || echo unfinished
}

# Fetches what the canaries' run RUN_ID wrote down to CANARIES, asking again while
# GitHub does not answer: a failure in it must not pass for none. A run that
# wrote nothing leaves no file.
fetch_canaries() {
    local error failures=0
    while :; do
        rm -rf -- "${CANARIES%/*}"
        error=$(gh run download "$RUN_ID" -R "$GITHUB_REPOSITORY" -n canaries -D "${CANARIES%/*}" 2>&1 >/dev/null) && return 0
        case $error in *'no valid artifacts found'*|*'no artifact matches'*) return 0 ;; esac
        (((failures += 1) < SHIP_POLL_LIMIT)) \
            || fail "cannot read what the canaries of $TAG showed (${error##*$'\n'}): $RUN_URL. Run $AGAIN again to go on"
        sleep "$SHIP_POLL_SECONDS"
    done
}

# The tag of the newest release before VERSION that everybody was offered and that
# was not taken back; nothing without one. After one was taken back, GitHub's
# latest can be an older one. Fails when GitHub cannot be read.
newest_offered() {
    gh api --hostname github.com --paginate "repos/$GITHUB_REPOSITORY/releases?per_page=100" | jq -rs --arg version "$VERSION" '
        def key: ltrimstr("v") | split(".") | map(tonumber);
        if length == 0 then error("no answer") else . end
        | [.[][] | select(.draft == false and .prerelease != true and (.tag_name | test("^v[0-9]+\\.[0-9]+\\.[0-9]+$")))
            | .tag_name | select(key < ($version | key))]
        | max_by(key) // empty'
}

# The version the canaries update from, as scripts/release-canary and
# scripts/publish-release choose it.
canary_source() {
    local from
    from=$(newest_offered) && [[ -n $from ]] \
        || fail "cannot tell from GitHub which release the canaries of $TAG update from"
    printf '%s\n' "${from#v}"
}

canary_workflow_on_main() {
    repository_git cat-file -e "$MAIN:.github/workflows/$CANARY_WORKFLOW" 2>/dev/null
}

start_canaries() {
    gh workflow run "$CANARY_WORKFLOW" -R "$GITHUB_REPOSITORY" --ref main -f "version=$VERSION" >/dev/null
}

# Starts the canaries of a release that is still to be signed, unless some are
# on their way. They get their machines and set the release before to work
# meanwhile, and update to this one once it is published. ship_canaries starts
# those that could not be started here, or gave up waiting.
prepare_canaries() {
    local row status=''
    [[ -z $CANARIES ]] && canary_workflow_on_main || return 0
    if row=$(newest_run "$CANARY_WORKFLOW" main workflow_dispatch "Canary $VERSION"); then
        read -r _ _ status _ <<< "$row"
        if [[ -n $status && $status != completed ]] || start_canaries; then return 0; fi
    fi
    printf 'The canaries of %s start once it is published.\n' "$TAG"
}

# Merges any canary-part-* artifacts already uploaded by RUN_ID into CANARIES
# when they give a passed or failed verdict for DIGEST. Sets PART_OUTCOME to
# passed, failed, or unfinished and PART_STATUS to verdict, unfinished, empty,
# or error; returns 0 only on a verdict. Only reads parts on attempt 1 so a
# rerun never reads an earlier attempt's part. Any read or merge failure leaves
# PART_OUTCOME=unfinished so ship falls back to merge.
try_canary_parts() {
    local digest=$1 artifacts_json part_info expected_parts part_key parts_dir merged file outcome
    local -a part_files=() part_args=()
    PART_OUTCOME=unfinished
    PART_STATUS=empty
    [[ $RUN_ATTEMPT == 1 ]] || return 1
    if ! artifacts_json=$(gh api --method GET "repos/$GITHUB_REPOSITORY/actions/runs/$RUN_ID/artifacts" \
        -F per_page=100 2>/dev/null); then
        PART_STATUS=error
        return 1
    fi
    if ! part_info=$(jq -er '
        [(.artifacts // [])[]
            | select(.expired != true and (.name | type == "string") and (.name | startswith("canary-part-")))
            | {id: (.id | tostring), name}]
        | sort_by(.name, .id)
        | if length == 0 then "0\t"
          elif ([.[].name] | unique | length) != length then error("duplicate part artifact names")
          else "\(length)\t\(map("\(.id):\(.name)") | join(","))" end
    ' <<< "$artifacts_json" 2>/dev/null); then
        PART_STATUS=error
        return 1
    fi
    IFS=$'\t' read -r expected_parts part_key <<< "$part_info"
    if [[ -z $part_key || $expected_parts == 0 ]]; then
        PART_STATUS=empty
        return 1
    fi
    if [[ $part_key == "$LAST_PART_KEY" ]]; then
        PART_STATUS=unfinished
        return 1
    fi
    parts_dir=$SHIP_DIR/$RUN_ID-$RUN_ATTEMPT/parts
    merged=$SHIP_DIR/$RUN_ID-$RUN_ATTEMPT/merged-parts.json
    rm -rf -- "$parts_dir" "$merged"
    mkdir -p -- "$parts_dir"
    if ! gh run download "$RUN_ID" -R "$GITHUB_REPOSITORY" -p 'canary-part-*' -D "$parts_dir" >/dev/null 2>&1; then
        PART_STATUS=error
        return 1
    fi
    mapfile -d '' -t part_files < <(find "$parts_dir" -type f -name '*.json' -print0 | LC_ALL=C sort -z)
    # Do not cache LAST_PART_KEY if GitHub served fewer files than listed.
    if ((${#part_files[@]} < expected_parts)); then
        PART_STATUS=error
        return 1
    fi
    for file in "${part_files[@]}"; do
        part_args+=(--part "$file")
    done
    if ! /usr/bin/python3 "$ROOT_DIR/scripts/release-canary" merge \
        --version "$VERSION" --output "$merged" "${part_args[@]}" >/dev/null 2>&1; then
        PART_STATUS=error
        return 1
    fi
    LAST_PART_KEY=$part_key
    outcome=$(canary_outcome "$merged" "$digest")
    if [[ $outcome == passed || $outcome == failed ]]; then
        mkdir -p -- "${CANARIES%/*}"
        mv -f -- "$merged" "$CANARIES"
        PART_OUTCOME=$outcome
        PART_STATUS=verdict
        return 0
    fi
    PART_STATUS=unfinished
    return 1
}

# Waits for a canary verdict on DIGEST from a run newer than AFTER, setting
# RUN_ID, RUN_ATTEMPT, RUN_URL, CANARIES and CANARY_OUTCOME. Accepts passed or
# failed as soon as uploaded canary-part-* artifacts decide it, cancels what is
# left of the run, and falls back to the merge job's canaries artifact if parts
# cannot be read.
await_canaries() {
    local digest=$1 after=$2 row status shown='' seen_run='' missing=0 failures=0 part_failures=0
    local LAST_PART_KEY='' PART_OUTCOME=unfinished PART_STATUS=empty
    CANARY_OUTCOME=unfinished
    while :; do
        if row=$(newest_run "$CANARY_WORKFLOW" main workflow_dispatch "Canary $VERSION"); then
            failures=0
            read -r RUN_ID RUN_ATTEMPT status RUN_URL <<< "$row"
            if [[ -n $row && "$RUN_ID $RUN_ATTEMPT" != "$after" ]]; then
                missing=0
                if [[ $seen_run != "$RUN_ID $RUN_ATTEMPT" ]]; then
                    seen_run="$RUN_ID $RUN_ATTEMPT"
                    shown=''
                    LAST_PART_KEY=''
                fi
                CANARIES=$SHIP_DIR/$RUN_ID-$RUN_ATTEMPT/canaries.json
                if [[ $status == completed ]]; then
                    fetch_canaries
                    CANARY_OUTCOME=$(canary_outcome "$CANARIES" "$digest")
                    if [[ $CANARY_OUTCOME == unfinished && ! -f $CANARIES ]]; then
                        part_failures=0
                        while :; do
                            if try_canary_parts "$digest"; then
                                CANARY_OUTCOME=$PART_OUTCOME
                                break
                            fi
                            [[ $PART_STATUS == error ]] || break
                            (((part_failures += 1) < SHIP_POLL_LIMIT)) || break
                            sleep "$SHIP_POLL_SECONDS"
                        done
                    fi
                    return 0
                fi
                [[ -n $shown ]] || printf '  %s\n' "$RUN_URL"
                shown=true
                if try_canary_parts "$digest"; then
                    CANARY_OUTCOME=$PART_OUTCOME
                    gh run cancel "$RUN_ID" -R "$GITHUB_REPOSITORY" >/dev/null 2>&1 || :
                    return 0
                fi
            elif (((missing += 1) >= SHIP_POLL_LIMIT)); then
                return 1
            fi
        elif (((failures += 1) >= SHIP_POLL_LIMIT)); then
            fail "cannot read the runs of $CANARY_WORKFLOW on GitHub; run $AGAIN again to go on"
        fi
        sleep "$SHIP_POLL_SECONDS"
    done
}

# Sets CANARIES to a file which says that a Linux computer and a Mac updated to
# the nightly from the release everybody has. If one of them could not, ship gives the release up; one that was
# to be offered stays a nightly, as main may have gone on from it.
ship_canaries() {
    local digest outcome row after='' started=false
    local -a run=("$CANARY_WORKFLOW" main workflow_dispatch "Canary $VERSION")
    digest=$(published_metadata) || exit 1
    CANARY_FROM=$(canary_source) || exit 1
    if [[ -n $CANARIES ]]; then
        [[ -f $CANARIES ]] || fail "there is no $CANARIES"
        outcome=$(canary_outcome "$CANARIES" "$digest")
        [[ $outcome != failed ]] || canaries_failed "a canary could not update to it"
        [[ $outcome == passed ]] || fail "$CANARIES does not say that both canaries updated from $CANARY_FROM to $TAG with metadata $digest; see docs/releasing.md#canaries"
        return
    fi
    if ! canary_workflow_on_main; then
        print_canary_steps
        exit 1
    fi
    scratch_directory
    row=$(newest_run "${run[@]}") || fail "cannot read the runs of $CANARY_WORKFLOW on GitHub; run $AGAIN again to go on"
    while :; do
        if [[ -z $row ]]; then
            start_canaries || fail "cannot start the canaries of $TAG; run $AGAIN again to go on"
            started=true
        fi
        await_canaries "$digest" "$after" || fail "GitHub has not started the canaries of $TAG; run $AGAIN again to go on"
        case $CANARY_OUTCOME in
            passed) step "A fresh Linux and a fresh Mac machine updated from $CANARY_FROM to $TAG"; return ;;
            failed) canaries_failed "a canary could not update to it ($RUN_URL)" ;;
        esac
        # Machines that never ran or broke off say nothing about the release.
        [[ $started == false ]] || fail "the canaries of $TAG did not finish, so it stays a nightly: $RUN_URL. Run $AGAIN again to start them anew"
        after="$RUN_ID $RUN_ATTEMPT" row=
    done
}

canaries_failed() {
    [[ $COMMAND == ship ]] || fail "$TAG is not offered to everybody: $1. If the fault was not in $TAG, run its canaries anew, then this again: gh workflow run $CANARY_WORKFLOW -R $GITHUB_REPOSITORY --ref main -f version=$VERSION"
    give_up_shipped "$1"
}

# Whether version $1 is given and not newer than $2.
up_to() {
    [[ -n $1 && $(printf '%s\n' "$1" "$2" | sort -V | tail -n1) == "$2" ]]
}

# Has the new file take the place of the old one, if that is still there.
place_nightly() {
    local assets name state url old='' new=''
    assets=$(gh release view "$NIGHTLY_RELEASE" -R "$GITHUB_REPOSITORY" --json assets \
        --jq '.assets[] | "\(.name) \(.state) \(.apiUrl)"') || return 1
    while read -r name state url; do
        case $name in
            "$NIGHTLY_FILE") old=${url##*/} ;;
            "$NIGHTLY_UPLOADING") [[ $state != uploaded ]] || new=${url##*/} ;;
        esac
    done <<< "$assets"
    [[ -n $new ]] || { echo "GitHub does not list $NIGHTLY_UPLOADING as uploaded" >&2; return 1; }
    [[ -z $old ]] || gh api --hostname github.com --method DELETE "repos/$GITHUB_REPOSITORY/releases/assets/$old" >/dev/null \
        || return 1
    gh api --hostname github.com --method PATCH "repos/$GITHUB_REPOSITORY/releases/assets/$new" -f "name=$NIGHTLY_FILE" >/dev/null
}

# Sets NAMED to the version offered to those who get nightlies, and WITHHELD to the
# last one they are not to be offered, each empty without one. Finishes a replacement
# of the file that was cut off once the old one was gone. NIGHTLY_EXISTS says whether
# the release is there at all.
read_nightly() {
    local file error named
    NAMED='' WITHHELD='' NIGHTLY_EXISTS=true
    scratch_directory
    error=$SHIP_DIR/nightly-error
    # A file whose upload broke off is listed too, but can't be downloaded.
    if ! file=$(gh release view "$NIGHTLY_RELEASE" -R "$GITHUB_REPOSITORY" --json assets \
            --jq "[.assets[] | select(.state == \"uploaded\").name] as \$uploaded
                | \"$NIGHTLY_FILE\", \"$NIGHTLY_UPLOADING\" | select(IN(\$uploaded[]))" 2>"$error"); then
        if grep -qi 'not found' "$error"; then NIGHTLY_EXISTS=false; return 0; fi
    elif file=${file%%$'\n'*}; [[ -z $file ]]; then
        return 0
    elif named=$(gh release download "$NIGHTLY_RELEASE" -R "$GITHUB_REPOSITORY" -p "$file" -O - 2>"$error") \
            && { [[ $file == "$NIGHTLY_FILE" ]] || place_nightly 2>"$error"; }; then
        named=$(jq -r --arg pattern "$VERSION_PATTERN" '[.version, .withheld]
            | map(if type == "string" and test($pattern) then . else "none" end) | join(" ")' <<< "$named" 2>/dev/null) || named='none none'
        read -r NAMED WITHHELD <<< "$named"
        NAMED=${NAMED#none} WITHHELD=${WITHHELD#none}
        return 0
    fi
    printf '%s: cannot read which nightly is offered: %s\n' "$PROGRAM" "$(head -n1 "$error")" >&2
    return 1
}

# Has those who get nightlies offered the version $1, and never one up to $2 again
# unless somebody asks for it. Needs read_nightly first.
write_nightly() {
    jq -n --arg version "$1" --arg withheld "$2" \
        '{version: $version} + if $withheld == "" then {} else {withheld: $withheld} end' > "$SHIP_DIR/$NIGHTLY_UPLOADING" || return 1
    # Made without the file, it is public at once: gh keeps one with files a
    # draft until they are uploaded, and leaves it one if it is cut off.
    if [[ $NIGHTLY_EXISTS == false ]]; then
        gh release create "$NIGHTLY_RELEASE" -R "$GITHUB_REPOSITORY" --target main --prerelease --latest=false \
            --title 'The newest nightly' \
            --notes "Names the version of cagents offered to those who chose **Get nightly versions**. It holds no version itself, and is never deleted. See docs/releasing.md#nightlies." \
            >/dev/null || return 1
    fi
    # What is left of one that was cut off goes first, while the old file is still there.
    gh release upload "$NIGHTLY_RELEASE" "$SHIP_DIR/$NIGHTLY_UPLOADING" -R "$GITHUB_REPOSITORY" --clobber >/dev/null || return 1
    place_nightly
}

# Has those who get nightlies offered VERSION, unless they are offered a newer one
# or it was withheld. With "again", also if it was withheld. NAMED is what they are
# offered then.
offer_nightly() {
    read_nightly || return 1
    if [[ -n $NAMED ]] && ! up_to "$NAMED" "$VERSION"; then
        printf 'Those who get nightlies are offered v%s already, which is newer.\n' "$NAMED"
        return 0
    fi
    if [[ ${1:-} != again ]] && up_to "$VERSION" "$WITHHELD"; then
        printf 'Those who get nightlies are not offered %s, as it was withheld. To offer it to them again: scripts/release nightly %s\n' "$TAG" "$VERSION"
        return 0
    fi
    # One before it stays withheld, as computers can still have that ready.
    # A file that names VERSION can withhold it too, where it is what everybody is offered.
    if [[ $NAMED != "$VERSION" || $WITHHELD == "$VERSION" ]]; then
        [[ $WITHHELD != "$VERSION" ]] || WITHHELD=''
        write_nightly "$VERSION" "$WITHHELD" || return 1
    fi
    NAMED=$VERSION
    printf 'Those who get nightlies are offered %s.\n' "$TAG"
}

# Has those who get nightlies not offered VERSION, now or by a ship that goes on.
# If it is what they are offered, they are offered what everybody is.
withhold_nightly() {
    local instead withheld latest
    read_nightly || return 1
    if [[ -z $NAMED ]] || up_to "$NAMED" "$VERSION"; then
        # They are offered what everybody is, where that is newer than the nightly named.
        latest=$(latest_release) || return 1
        [[ $latest != "$TAG" ]] || fail "everybody is offered $TAG; see docs/releasing.md#taking-a-release-back"
        instead=$NAMED
        [[ -n $NAMED && $NAMED != "$VERSION" ]] || instead=${latest#v}
        # A newer one that is withheld stays so.
        withheld=$(printf '%s\n' "$VERSION" "$WITHHELD" | sort -V | tail -n1)
        [[ $NAMED == "$instead" && $WITHHELD == "$withheld" ]] || write_nightly "$instead" "$withheld" || return 1
    elif ! up_to "$VERSION" "$WITHHELD"; then
        # They are offered a newer one, but can still have this one ready.
        write_nightly "$NAMED" "$VERSION" || return 1
    fi
}

print_withheld() {
    printf 'Those who get nightlies are not offered %s. Computers that have it keep it.\n' "$TAG"
}

# Has those who get nightlies offered the nightly that ship made. One that leads
# builds of an older trust generation to a release that everybody isn't offered
# any more is withheld instead, so that main can still go on to the next version.
# NAMED is VERSION then only if they are offered it.
offer_shipped() {
    local releases astray leads
    scratch_directory
    releases=$(published_releases) || return 1
    astray=$(leads_astray "$TAG" "$releases") || return 1
    if [[ -z $astray ]]; then
        offer_nightly
        return
    fi
    withhold_nightly || return 1
    NAMED=
    read -r leads _ <<< "$astray"
    print_withheld
    printf 'It leads builds of an older trust generation to %s, which is not offered to everybody now.\n' "$leads"
}

withhold() {
    local state named
    trap remove_scratch EXIT
    trap 'exit 1' HUP INT TERM
    state=$(release_state) || exit 1
    [[ $state != none && $state != draft ]] || fail "$TAG is not published"
    withhold_nightly || fail "$TAG may still be offered to those who get nightlies; run the same command again"
    # A newer one they are offered can lead builds of an older trust generation here.
    if [[ -n $NAMED ]] && ! up_to "$NAMED" "$VERSION"; then
        named=$(leads_to "v$NAMED") \
            || fail "those who get nightlies are not offered $TAG itself any more, but v$NAMED, which may still lead builds of an older trust generation to it"
        ! grep -q "^$TAG " <<< "$named" \
            || fail "v$NAMED, which those who get nightlies are offered, still leads builds of an older trust generation to $TAG. To stop that too: scripts/release withhold $NAMED"
    fi
    print_withheld
}

# Gives up the shipped version for REASON: main starts the next one.
give_up_shipped() {
    # An earlier ship can have offered it, before canaries that ran anew failed.
    withhold_nightly || fail "cannot stop offering $TAG to those who get nightlies; run $AGAIN again"
    print_withheld
    ABANDON_REASON=$1
    start_next_version
    step "Gave up $TAG"
    fail "$TAG stays a nightly that nobody is offered: $1. Once main has the repair, ship again: it releases the next version"
}

ship() {
    local state sha chosen body
    trap remove_scratch EXIT
    trap 'exit 1' HUP INT TERM
    AGAIN='scripts/release ship'
    read_origin
    VERSION=$(version_at "$MAIN") || exit 1
    TAG=v$VERSION
    sha=$(pushed_commit) || exit 1
    if [[ -z $sha ]]; then
        choose_shipped
        sha=$SHIP_SHA
        "$ROOT_DIR/scripts/release-actions" require-desktop-source "$sha" "$VERSION" || exit 1
        require_update_sources "$sha"
        print_shipped_notes "$sha"
        name_displaced "$sha"
        [[ $DRY_RUN == false ]] || return 0
        require_rehearsals "$sha"
        confirm_shipped
        # Without the commit, ship would choose anew.
        AGAIN="scripts/release ship --commit $sha"
        printf 'Interrupted, it goes on with: %s\n' "$AGAIN"
        [[ $SHIP_READY == true ]] || await_ready "$sha"
        await_rehearsal "$sha"
        require_unreleased
        start_shipped "$sha"
        AGAIN='scripts/release ship'
        state=none
    else
        # Main declares a version whose tag is pushed until that release is done.
        if [[ -n $COMMIT ]]; then
            chosen=$(commit_on_main "$COMMIT") || exit 1
            [[ $chosen == "$sha" ]] || fail "$TAG is on its way, from $sha: finish it first, without --commit"
        fi
        state=$(release_state) || exit 1
        case $state in
            none) printf '%s is tagged, and not signed yet.\n' "$TAG" ;;
            published) printf '%s is offered to everybody already.\n' "$TAG" ;;
            *) printf '%s is a %s.\n' "$TAG" "$state" ;;
        esac
        [[ $DRY_RUN == false ]] || return 0
        # Origin's release tags never move, so they win over any made here.
        repository_git fetch --quiet --no-tags origin '+refs/tags/v*:refs/tags/v*' || fail 'cannot fetch the release tags from origin'
    fi
    if [[ $state == none || $state == draft ]]; then
        # Just confirmed, it was looked at above.
        [[ -n ${SHIP_SHA:-} ]] || require_rehearsals "$sha"
        prepare_canaries
        ship_draft "$sha"
        state=prerelease
    fi
    if [[ $state == prerelease ]]; then
        ship_canaries
        body=$(gh release view "$TAG" -R "$GITHUB_REPOSITORY" --json body --jq '.body // ""') || fail "cannot read $TAG on GitHub; run $AGAIN again"
        if [[ $body == *"$OFFERED_MARKER"* ]]; then
            printf '%s was taken back, so nobody is offered it.\n' "$TAG"
            NAMED=
        else
            offer_shipped || fail "$TAG may not be offered to those who get nightlies yet; run $AGAIN again"
        fi
    fi
    start_next_version
    step 'Started the next version on main'
    [[ $state == prerelease ]] || return 0
    printf '%s is out as a nightly, %s after ship began.\n' "$TAG" "$(duration "$SECONDS")"
    # Withheld or taken back, it is not one to use and offer.
    [[ $NAMED != "$VERSION" ]] || print_offer_steps
}
