# Read the signatures of a release's metadata. The caller has a private WORK_DIR.

# An allowed-signers file for the trusted key lines of a release-keys.pub.
allowed_signers() {
    sed -n 's/^[[:space:]]*\(ssh-ed25519\|sk-ssh-ed25519@openssh\.com\) \([A-Za-z0-9+/=]*\).*$/cagents-release namespaces="cagents-release" \1 \2/p' <<< "$1"
}

# The armored signatures in a signature file, one file each under DIRECTORY.
# A file may hold several, as during a change of keys; the updater accepts
# one by a key it trusts, and refuses any other text and more than four.
split_signatures() {
    local file=$1 directory=$2 line count=0 inside=false
    mkdir -p -- "$directory"
    while IFS= read -r line || [[ -n $line ]]; do
        if ! "$inside"; then
            [[ -z ${line//[[:space:]]/} ]] && continue
            [[ $line == '-----BEGIN SSH SIGNATURE-----' ]] || return 1
            ((count += 1))
            ((count <= 4)) || return 1
            inside=true
        fi
        printf '%s\n' "$line" >> "$directory/$count.sig"
        [[ $line != '-----END SSH SIGNATURE-----' ]] || inside=false
    done < "$file"
    ! "$inside" && ((count > 0)) || return 1
    printf '%s\n' "$count"
}

# Whether the signature file SIG holds a signature of METADATA by a key in
# the allowed-signers file ALLOWED.
verify_signature() {
    local metadata=$1 sig=$2 allowed=$3 blocks block
    rm -rf -- "$WORK_DIR/signatures"
    blocks=$(split_signatures "$sig" "$WORK_DIR/signatures") || return 1
    for ((block = 1; block <= blocks; block++)); do
        if ssh-keygen -q -Y verify -f "$allowed" -I cagents-release -n cagents-release \
                -s "$WORK_DIR/signatures/$block.sig" < "$metadata" >/dev/null 2>&1; then
            return 0
        fi
    done
    return 1
}
