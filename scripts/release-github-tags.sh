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
