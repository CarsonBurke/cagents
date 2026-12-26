# What the description of a release says from the moment everybody is offered it.
# A nightly is a prerelease without it; a prerelease with it was taken back.
# shellcheck disable=SC2034  # Read by the scripts that source this.
OFFERED_MARKER='<!-- offered to everybody -->'

# What GitHub's page calls the release TAG, with the KIND it is, if any.
release_title() {
    printf 'cagents and ceditor %s%s\n' "$1" "${2:+ ($2)}"
}

# Read a tag from GitHub as TAG_OBJECT COMMIT, peeling annotated tags.
github_release_tag() {
    local tag=$1 endpoint object fields sha kind tag_object= depth=0
    endpoint="repos/$REPOSITORY/git/ref/tags/$tag"
    while :; do
        object=$(GH_HOST=github.com GH_PROMPT_DISABLED=1 gh api --hostname github.com "$endpoint") \
            || fail "cannot read $tag from GitHub ($endpoint)"
        fields=$(jq -er '.object | select(.sha | test("^[0-9a-f]{40}$|^[0-9a-f]{64}$")) | [.sha, .type] | @tsv' <<< "$object") \
            || fail "invalid Git object for $tag from GitHub"
        read -r sha kind <<< "$fields"
        tag_object=${tag_object:-$sha}
        case $kind in
            commit) printf '%s %s\n' "$tag_object" "$sha"; return ;;
            tag)
                ((depth += 1))
                ((depth <= 16)) || fail "remote $tag has an excessive annotated-tag chain"
                endpoint="repos/$REPOSITORY/git/tags/$sha"
                ;;
            *) fail "remote $tag does not resolve to a commit" ;;
        esac
    done
}

check_published_tag_commit() {
    local tag=$1 local_commit=$2 remote
    remote=$(github_release_tag "$tag") || return 1
    [[ ${remote#* } == "$local_commit" ]] \
        || fail "the published $tag points to ${remote#* }, but the local tag points to $local_commit; fetch the tag from GitHub"
}

# The name that builds of a trust generation read their metadata by
# (src/update/feed.rs).
metadata_name() {
    if (($1 == 1)); then printf 'release-metadata.json\n'; else printf 'release-metadata-%s.json\n' "$1"; fi
}

# The version in metadata FILE, or nothing.
metadata_version() {
    jq -r '.version // empty' "$1" 2>/dev/null || :
}

# The first of the published release TAGs, oldest first, that carries its own
# metadata as NAME, an older generation's: builds of that one update to it. The
# others name another release there, whose signature those builds may not trust.
# Leaves NAME and its signature in DIRECTORY.
first_release_leading_on() {
    local name=$1 directory=$2 tag
    shift 2
    for tag; do
        GH_HOST=github.com GH_PROMPT_DISABLED=1 gh release download "$tag" --repo "$REPOSITORY" \
            --dir "$directory" --pattern "$name" --pattern "$name.sig" --clobber >&2 \
            || fail "cannot download $name from the published $tag"
        [[ $(metadata_version "$directory/$name") != "${tag#v}" ]] || { printf '%s\n' "$tag"; return; }
    done
}

# Release sources come from this checkout's own objects: a caller's Git
# routing or replace refs must not substitute another commit's files.
release_source_git() (
    unset GIT_DIR GIT_WORK_TREE GIT_COMMON_DIR GIT_INDEX_FILE \
        GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES
    GIT_NO_REPLACE_OBJECTS=1 git -C "$ROOT_DIR" "$@"
)

# The daemon protocol of COMMIT, read at the commit, never from the working
# tree. NAME names it in errors.
release_protocol_at() {
    local commit=$1 name=$2 source protocol
    source=$(release_source_git show "$commit:src/terminal/ipc.rs") || fail "$name has no src/terminal/ipc.rs"
    protocol=$(sed -n 's/^pub const PROTOCOL_VERSION: u16 = \([0-9]*\);$/\1/p' <<< "$source")
    [[ $protocol =~ ^[1-9][0-9]*$ ]] || fail "cannot read the daemon protocol at $name"
    printf '%s\n' "$protocol"
}

# Refuse TAG at COMMIT unless its src/update/source.rs keeps every published
# release before it a live-update source, given as EARLIER_TAG EARLIER_COMMIT
# pairs: an installed build of one it drops could not update to TAG.
require_published_update_sources() {
    local commit=$1 tag=$2 protocol options sources
    shift 2
    (($#)) || return 0
    sources=$(release_source_git show "$commit:src/update/source.rs") || fail "$tag has no src/update/source.rs"
    protocol=$(release_protocol_at "$commit" "$tag") || exit 1
    options=(--target-protocol "$protocol")
    while (($#)); do
        protocol=$(release_protocol_at "$2" "$1") || exit 1
        options+=(--published-source "$1" "$protocol")
        shift 2
    done
    "$ROOT_DIR/scripts/check-update-sources" "${options[@]}" <<< "$sources" \
        || fail "$tag drops a published live-update source. Keep each protocol above in RELEASED_SOURCES, not RETIRED_SOURCES (src/update/source.rs), on main, and release a commit that has it; if $tag is on origin already, its version is spent: abandon it and release the next"
}
