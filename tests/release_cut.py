#!/usr/bin/env python3
"""Exercise `scripts/release cut` and `publish` against a private repository,
a stand-in build host reached through stand-in ssh and scp, and stand-in
GitHub, signing and publishing tools. Nothing builds, signs or publishes."""

import fcntl
import hashlib
import json
import os
import re
import select
from pathlib import Path
import shutil
import signal
import subprocess
import time
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
TARGET = "x86_64-unknown-linux-gnu"
HANG_GUARD = 120

SSH = r"""#!/bin/bash
# As ssh HOST bash -s -- ARGS: the script on standard input runs on the host.
# Like ssh, it joins the arguments for the remote shell to parse again.
host=$1; shift
[[ $1 == bash ]] || { echo "unexpected ssh: $*" >&2; exit 99; }
echo "$host $*" >> "$FIXTURE/ssh.log"
# The remote side outlives the client, which an interrupt ends at once.
HOME=$FIXTURE/host bash -c "$*" <&0 &
trap 'exit 255' INT TERM
status=0
wait "$!" || status=$?
if [[ $status == 0 && ${@: -1} == stream && -p $FIXTURE/linux-streamed ]]; then
    # Evict the published copy while the Mac still holds its preparation.
    rm -rf -- "$FIXTURE/host/.local/state/cagents-prebuilt/bundles/${@: -2:1}"
    printf 'streamed\n' > "$FIXTURE/linux-streamed"
fi
exit "$status"
"""

SCP = r"""#!/bin/bash
args=()
for argument in "$@"; do
    if [[ $argument == mac-a:*/dist/*.tar.gz && -p $FIXTURE/macos-copy-ready ]]; then
        printf 'ready\n' > "$FIXTURE/macos-copy-ready"
        read -r -t 30 unused < "$FIXTURE/macos-copy-resume" || exit 99
    fi
    case $argument in -q|-r|--) ;; *:*) args+=("$FIXTURE/host/${argument#*:}") ;; *) args+=("$argument") ;; esac
done
exec cp -r "${args[@]}"
"""

# The host's prebuild-release: its status is the fixture's, and what it is
# asked is recorded. wait bundles the requested commit from waiting/SHA.
PREBUILD = r"""#!/bin/bash
fixture=$FIXTURE
while [[ $1 == --* ]]; do shift 2; done
echo "$*" >> "$fixture/prebuild.log"
case $1 in
    status) cat "$fixture/status.json" ;;
    pin) [[ ! -e $fixture/pin-fails ]] ;;
    unpin|request) ;;
    wait)
        if [[ -p $fixture/macos-started ]]; then
            read -r -t 15 started <> "$fixture/macos-started" || exit 99
            [[ $started == started ]] || exit 99
        fi
        if [[ -p $fixture/wait-ready ]]; then
            trap 'touch "$fixture/wait-cancelled"; exit 143' TERM
            printf 'waiting\n' > "$fixture/wait-ready"
            read -r -t 15 unused <>"$fixture/wait-release" || exit 99
        fi
        [[ ! -e $fixture/linux-package-failed ]] || exit 1
        mv "$fixture/waiting/$2" "$HOME/.local/state/cagents-prebuilt/bundles/$2"
        echo "$2" ;;
esac
"""

SENTINEL = r"""#!/bin/bash
echo "$*" >> "$FIXTURE/sentinel.log"
if [[ -p $FIXTURE/wait-ready ]]; then
    read -r ready < "$FIXTURE/wait-ready"
fi
exit "$(cat "$FIXTURE/sentinel-status" 2>/dev/null || echo 0)"
"""

GH = r"""#!/bin/bash
echo "$*" >> "$FIXTURE/gh.log"
# What GitHub answers first, a line each: "HTTP …" is a failure to answer.
early=$FIXTURE/early-$1-$2
if [[ -s $early && ( $2 != list || $* != *release-canary.yml* ) ]]; then
    read -r answer < "$early"
    sed -i 1d "$early"
    [[ $answer != HTTP* ]] || { echo "$answer" >&2; exit 1; }
    printf '%s\n' "$answer"
    exit 0
fi
# The release that names the nightly on offer, whose files are nightly/ here. What
# nightly-fails-STEP names does not happen, and after nightly-cut-STEP nobody hears of it.
if [[ $1 == release && $3 == nightly && $2 != list || $1 == api && $6 == */releases/assets/* ]]; then
    named=$FIXTURE/nightly/cagents-nightly.json
    uploading=$FIXTURE/nightly/cagents-nightly.uploading.json
    step=$2
    [[ $1 == release ]] || step=$5
    # gh deletes the file it replaces before it uploads the new one.
    [[ $step != upload || ! -e $FIXTURE/nightly-fails-upload ]] || rm -f "$FIXTURE/nightly/${4##*/}"
    [[ ! -e $FIXTURE/nightly-fails-$step ]] || { echo "HTTP 502: Bad Gateway" >&2; exit 1; }
    [[ $step == create || -d $FIXTURE/nightly ]] || { echo "release not found" >&2; exit 1; }
    case $step in
        view)
            # A broken upload leaves a file that is listed, but is not there.
            for file in "$named" "$uploading"; do
                [[ ! -e $file ]] || jq -n --arg name "${file##*/}" \
                    --arg state "$([[ $file == "$named" && -e $FIXTURE/nightly-broken ]] && echo starter || echo uploaded)" \
                    --arg id "$([[ $file == "$named" ]] && echo 901 || echo 902)" '{name: $name, state: $state,
                        apiUrl: "https://api.github.com/repos/CarsonBurke/cagents/releases/assets/\($id)"}'
            done | jq -s '{assets: .}' | jq -r "${@: -1}" ;;
        create)
            [[ ! -d $FIXTURE/nightly && " $* " == *" --prerelease --latest=false "* ]] || exit 1
            mkdir "$FIXTURE/nightly" ;;
        upload)
            file=$FIXTURE/nightly/${4##*/}
            [[ ( $file == "$named" || $file == "$uploading" ) && ( ! -e $file || " $* " == *" --clobber "* ) ]] || exit 1
            cp "$4" "$file"
            [[ $file != "$named" ]] || rm -f "$FIXTURE/nightly-broken" ;;
        download)
            file=$uploading
            [[ " $* " != *" -p cagents-nightly.json -O - "* ]] || file=$named
            [[ $file == "$named" || " $* " == *" -p cagents-nightly.uploading.json -O - "* ]] || exit 1
            [[ -e $file && ( $file != "$named" || ! -e $FIXTURE/nightly-broken ) ]] || { echo "HTTP 404: Not Found" >&2; exit 1; }
            cat "$file" ;;
        DELETE)
            [[ $6 == */901 && -e $named ]] || exit 1
            rm -f "$named" "$FIXTURE/nightly-broken" ;;
        PATCH)
            # GitHub keeps names apart.
            [[ $6 == */902 && -e $uploading && ! -e $named && "$7 $8" == "-f name=cagents-nightly.json" ]] || exit 1
            mv "$uploading" "$named" ;;
        *) exit 99 ;;
    esac
    [[ ! -e $FIXTURE/nightly-cut-$step ]] || { echo "connection reset" >&2; exit 1; }
    exit 0
fi
case "$1 $2" in
    "pr create") echo "https://github.com/fixture/repository/pull/77" ;;
    "pr list") cat "$FIXTURE/open-pr" 2>/dev/null ;;
    "release view")
        # One that github_releases lists is as PATCH or an offer left it there.
        listed=$(jq -c --arg tag "$3" '.[] | select(.tag_name == $tag)
            | {isDraft: .draft, isPrerelease: .prerelease, body}' "$FIXTURE/releases.json" 2>/dev/null)
        body=$(cat "$FIXTURE/release-body" 2>/dev/null)
        if [[ " $* " == *" tagName "* && -e $FIXTURE/releases.json ]]; then
            jq -r '.[] | select(.latest).tag_name' "$FIXTURE/releases.json"
        elif [[ " $* " == *" tagName "* ]]; then cat "$FIXTURE/published" 2>/dev/null || echo v0.2.3
        elif [[ -e $FIXTURE/view-fails ]]; then echo "HTTP 502: Bad Gateway" >&2; exit 1
        elif [[ ! -e $FIXTURE/release-state && -z $listed ]]; then echo "release not found" >&2; exit 1
        else
            case $(cat "$FIXTURE/release-state" 2>/dev/null) in
                draft) json='{"isDraft": true, "isPrerelease": true}' ;;
                prerelease) json='{"isDraft": false, "isPrerelease": true}' ;;
                published) json='{"isDraft": false, "isPrerelease": false}' ;;
            esac
            [[ -z $listed ]] || { json=$listed; body=$(jq -r .body <<< "$listed"); }
            # The files with GitHub's digests: the draft's, or a local cut's.
            files=$FIXTURE/drafts/$3
            [[ -d $files ]] || files=$FIXTURE/bundles/${3#v}
            assets=$(cd "$files" 2>/dev/null && sha256sum -- * | jq -R 'split("  ") | {name: .[1], digest: "sha256:\(.[0])"}' | jq -s .)
            jq -r "${@: -1}" <<< "$(jq --argjson assets "${assets:-[]}" --arg body "$body" \
                '.assets = $assets | .body = $body' <<< "$json")"
        fi ;;
    "run list")
        # The canaries' runs, each of which ends after one look at it unless
        # canary-stay-running keeps it in progress to test part-artifact polling.
        if [[ " $* " == *" release-canary.yml "* ]]; then
            runs=$FIXTURE/canary-runs
            [[ -e $runs ]] || { echo '[]'; exit 0; }
            cat "$runs"
            if [[ ! -e $FIXTURE/canary-stay-running ]]; then
                jq '.[0].status = "completed"' "$runs" > "$runs.next" && mv "$runs.next" "$runs"
            fi
            exit 0
        fi
        # The tag's run, which leaves the draft its files were prepared for.
        [[ ! -e $FIXTURE/release-state && -e $FIXTURE/signs ]] && echo draft > "$FIXTURE/release-state"
        cat "$FIXTURE/runs" 2>/dev/null \
        || echo '[{"databaseId": 1, "status": "completed", "conclusion": "success", "attempt": 1, "displayTitle": "Release", "url": "https://github.com/CarsonBurke/cagents/actions/runs/1"}]' ;;
    "run rerun")
        [[ -e $FIXTURE/rerun-runs ]] || exit 1
        mv "$FIXTURE/rerun-runs" "$FIXTURE/runs" ;;
    "run cancel")
        if [[ -e $FIXTURE/canary-runs ]]; then
            jq --argjson id "$3" 'map(if .databaseId == $id then .status = "completed" else . end)' \
                "$FIXTURE/canary-runs" > "$FIXTURE/canary-runs.next" && mv "$FIXTURE/canary-runs.next" "$FIXTURE/canary-runs"
        fi ;;
    "workflow run")
        [[ " $* " != *" release.yml "* ]] || exit 0
        # Starts the next run of the canaries, whose result is canaries-ID.json.
        id=$(($(jq '.[0].databaseId' "$FIXTURE/canary-runs" 2>/dev/null || echo 500) + 1))
        input=${@: -1}
        jq -n --argjson id "$id" --arg title "Canary ${input#version=}" '[{databaseId: $id, attempt: 1, status: "in_progress",
            displayTitle: $title, url: "https://github.com/CarsonBurke/cagents/actions/runs/\($id)"}]' > "$FIXTURE/canary-runs" ;;
    "run download")
        if [[ " $* " == *" qualified-release-metadata-1 "* ]]; then
            mkdir -p "${@: -1}" && cp "$FIXTURE/complete-metadata.json" "${@: -1}/release-metadata.json"
            exit
        fi
        if [[ " $* " == *" -p canary-part-* "* ]]; then
            src=$FIXTURE/canary-parts-$3
            if [[ -e $FIXTURE/canary-part-shortfall-$3 ]]; then
                rm -f "$FIXTURE/canary-part-shortfall-$3"
                mkdir -p "${@: -1}"
                first=$(ls -A "$src" 2>/dev/null | head -n1)
                [[ -n $first ]] || { echo "no artifact matches any of the names or patterns provided" >&2; exit 1; }
                cp -r "$src/$first" "${@: -1}/"
                exit 0
            fi
            [[ -d $src && -n $(ls -A "$src" 2>/dev/null) ]] || { echo "no artifact matches any of the names or patterns provided" >&2; exit 1; }
            mkdir -p "${@: -1}" && cp -r "$src/." "${@: -1}/"
            exit 0
        fi
        [[ -e $FIXTURE/canaries-$3.json ]] || { echo "no artifact matches any of the names or patterns provided" >&2; exit 1; }
        mkdir -p "${@: -1}" && cp "$FIXTURE/canaries-$3.json" "${@: -1}/canaries.json" ;;
    "release download")
        [[ ! -e $FIXTURE/downloads-fail ]] || { echo 'HTTP 502: Bad Gateway' >&2; exit 1; }
        version=${3#v} patterns=()
        while (($#)); do [[ $1 == -D ]] && directory=$2; [[ $1 == -p ]] && patterns+=("$2"); shift; done
        cd "$directory"
        # A draft serves the files the fixture left for it that match.
        if [[ -d $FIXTURE/drafts/v$version ]]; then
            for file in "$FIXTURE/drafts/v$version"/*; do
                for pattern in "${patterns[@]}"; do
                    [[ ${file##*/} != $pattern ]] || cp "$file" .
                done
            done
            exit 0
        fi
        echo "archive of $version" > "cagents-$version-x86_64-unknown-linux-gnu.tar.gz"
        echo "#!/bin/sh" > install.sh
        sha256sum "cagents-$version-x86_64-unknown-linux-gnu.tar.gz" install.sh > SHA256SUMS ;;
    "release list") cat "$FIXTURE/published-releases" 2>/dev/null ;;
    "api --hostname")
        # A release tag as GitHub reads it, from the stand-in origin; or the
        # releases themselves, which PATCH changes as GitHub does.
        case $4 in
            --paginate)
                [[ ! -e $FIXTURE/releases-fail ]] || { echo 'gh: HTTP 502' >&2; exit 1; }
                cat "$FIXTURE/releases.json" 2>/dev/null \
                    || jq -n --arg tag "$(cat "$FIXTURE/published" 2>/dev/null || echo v0.2.3)" \
                        '[{id: 1, tag_name: $tag, draft: false, prerelease: false}]'
                exit ;;
            --method)
                [[ $5 == PATCH && $6 == repos/CarsonBurke/cagents/releases/* && ! -e $FIXTURE/patch-${6##*/}-fails ]] || exit 1
                python3 - "$FIXTURE/releases.json" "${6##*/}" "${@:7}" <<'PATCH'
import json, sys
path, number, *words = sys.argv[1:]
fields = dict(word.split("=", 1) for word in words if "=" in word)
releases = json.load(open(path))
release = next(release for release in releases if release["id"] == int(number))
if fields.pop("make_latest") == "true":
    assert not release["prerelease"]
    for each in releases:
        each["latest"] = each is release
if "prerelease" in fields:
    release["prerelease"] = fields["prerelease"] == "true"
if "body" in fields:
    release["body"] = open(fields["body"].removeprefix("@")).read()
release["name"] = fields.get("name", release["name"])
json.dump(releases, open(path, "w"))
PATCH
                exit ;;
            repos/*/git/ref/tags/*)
                sha=$(git --git-dir="$FIXTURE/origin.git" rev-parse --verify "refs/tags/${4##*/}") || exit 1
                kind=$(git --git-dir="$FIXTURE/origin.git" cat-file -t "$sha") || exit 1 ;;
            repos/*/git/tags/*)
                contents=$(git --git-dir="$FIXTURE/origin.git" cat-file tag "${4##*/}") || exit 1
                sha=$(sed -n '1s/^object //p' <<< "$contents")
                kind=$(sed -n '2s/^type //p' <<< "$contents") ;;
            *) exit 99 ;;
        esac
        printf '{"object":{"sha":"%s","type":"%s"}}\n' "$sha" "$kind" ;;
    "variable list") [[ ! -e $FIXTURE/variables-fail ]] || exit 1
        echo '[{"name":"RELEASE_SIGNING_PUBLIC_KEY","value":"ssh-ed25519 FIXTURE"}]' ;;
    "api --silent")
        [[ $3 == --method && $4 == POST && $5 == repos/CarsonBurke/cagents/statuses/* ]] || exit 99
        [[ ! -e $FIXTURE/status-write-fails ]] || exit 1
        sha=${5##*/}
        mkdir -p "$FIXTURE/statuses"
        printf '{"sha":"%s","statuses":[{"context":"cagents/fw16-tests","state":"success"}]}\n' "$sha" \
            > "$FIXTURE/statuses/$sha" ;;
    "api --method")
        [[ $3 == GET ]] || exit 99
        case $4 in
            repos/*/actions/workflows/release.yml/runs)
                [[ -e $FIXTURE/qualified-runs ]] || exit 1
                cat "$FIXTURE/qualified-runs" ;;
            repos/*/actions/workflows/release-macos.yml/runs)
                cat "$FIXTURE/macos-runs" 2>/dev/null || printf '{"workflow_runs":[]}\n' ;;
            repos/*/actions/workflows/rust.yml/runs)
                [[ ! -e $FIXTURE/rust-runs-fail ]] || exit 1
                if [[ -e $FIXTURE/rust-runs ]]; then
                    cat "$FIXTURE/rust-runs"
                else
                    printf '{"workflow_runs":[]}\n'
                fi ;;
            repos/*/actions/workflows/rust-compile.yml/runs)
                cat "$FIXTURE/compile-runs" 2>/dev/null || printf '{"workflow_runs":[]}\n' ;;
            repos/*/actions/runs/*/artifacts)
                run=${4%/artifacts}
                run=${run##*/}
                seq=$FIXTURE/canary-artifacts-seq-$run
                if [[ -s $seq ]]; then
                    IFS= read -r line < "$seq"
                    if (($(wc -l < "$seq") > 1)); then
                        sed -i 1d "$seq"
                    fi
                    if [[ -d $FIXTURE/canary-parts-stage-$run ]]; then
                        rm -rf -- "$FIXTURE/canary-parts-$run"
                        mkdir -p "$FIXTURE/canary-parts-$run"
                        while IFS= read -r name; do
                            [[ -e $FIXTURE/canary-parts-stage-$run/$name ]] && cp -r "$FIXTURE/canary-parts-stage-$run/$name" "$FIXTURE/canary-parts-$run/$name"
                        done < <(jq -r '.artifacts[]?.name // empty' <<< "$line")
                    fi
                    printf '%s\n' "$line"
                else
                    cat "$FIXTURE/qualified-artifacts-$run"
                fi ;;
            repos/*/commits/*/status)
                [[ ! -e $FIXTURE/checks-fail ]] || exit 1
                sha=${4%/status}
                cat "$FIXTURE/check-${sha##*/}" 2>/dev/null || printf '{"statuses":[]}\n' ;;
            repos/*/actions/runs/*/jobs)
                run=${4%/jobs}
                run=${run%/attempts/1}
                [[ -e $FIXTURE/run-jobs-${run##*/} ]] || exit 1
                cat "$FIXTURE/run-jobs-${run##*/}" ;;
            repos/*/*)
                [[ $4 != */*/*/* ]] || exit 99
                echo 94 ;;
            *) exit 99 ;;
        esac ;;
esac
exit 0
"""

# Updates the workspace's Cargo.lock entries to the root manifest's version.
CARGO = r"""#!/bin/bash
echo "cargo $*" >> "$FIXTURE/calls.log"
status=$(cat "$FIXTURE/cargo-status" 2>/dev/null || echo 0)
((status == 0)) || exit "$status"
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml)
sed -i "s/^version = \".*/version = \"$version\"/" Cargo.lock
"""

# Checks nothing; pushes the tag as --push-tag does, unless told to refuse, and
# leaves the release a prerelease, or with --offer the latest release.
PUBLISH = r"""#!/bin/bash
# The summaries it is given are kept, and their path logged apart.
args=()
while (($#)); do
    if [[ $1 == --summaries ]]; then
        cp -- "$2" "$FIXTURE/summaries.json"
        echo "$2" >> "$FIXTURE/summaries.log"
        shift 2
    else
        args+=("$1"); shift
    fi
done
set -- "${args[@]}"
echo "publish-release $*" >> "$FIXTURE/calls.log"
status=$(cat "$FIXTURE/publish-status" 2>/dev/null || echo 0)
((status == 0)) || exit "$status"
[[ " $* " == *" --push-tag "* ]] && git -C "$(dirname "$0")/.." push -q origin "refs/tags/v$2"
if [[ " $* " == *" --offer "* ]]; then
    echo published > "$FIXTURE/release-state"
    echo "v$2" > "$FIXTURE/published"
    if [[ -e $FIXTURE/releases.json ]]; then
        jq --arg tag "v$2" 'map(.latest = (.tag_name == $tag) | if .latest then .prerelease = false else . end)' \
            "$FIXTURE/releases.json" > "$FIXTURE/releases.json.next" && mv "$FIXTURE/releases.json.next" "$FIXTURE/releases.json"
    fi
else
    echo prerelease > "$FIXTURE/release-state"
fi
exit 0
"""

# The commit's scripts/prove-update: records how it is run, and reports the
# fixture's outcome.
PROVE = r"""#!/bin/bash
# Knows "--app".
echo "$0 $*" >> "$FIXTURE/prove.log"
git -C "$(dirname "$0")" rev-parse HEAD >> "$FIXTURE/prove-heads.log" || exit 99
while (($#)); do
    case $1 in --feed) feed=$2 ;; --report) report=$2 ;; esac
    shift
done
ls "$feed/download" | sed "s|^|feed $feed offers |" >> "$FIXTURE/prove-feed.log"
ls "$feed/latest/download" | sed "s|^|feed $feed latest |" >> "$FIXTURE/prove-feed.log"
cat "$feed"/download/*/cagents-*.tar.gz > "$FIXTURE/proved-archive"
echo "prove-update: at work"
if [[ -e $FIXTURE/prove-report ]]; then
    cp "$FIXTURE/prove-report" "$report"
else
    echo '{"failures": [], "route": ["0.2.3", "0.2.4"], "draft_left": true, "restarted_ms": 1200, "app": [{"part": "window"}], "github_bytes": 9, "legs": [{"way": "by itself"}]}' > "$report"
fi
# Even a valid report and a successful exit on TERM must not make an interrupted run pass.
if [[ -e $FIXTURE/prove-hangs ]]; then
    trap 'echo stopped >> "$FIXTURE/prove-stopped"; exit 0' TERM
    echo running > "$FIXTURE/prove-running"
    sleep 60 & wait
fi
exit "$(cat "$FIXTURE/prove-status" 2>/dev/null || echo 0)"
"""

# scripts/rehearsal-key, without real keys or releases.
REHEARSE_UPDATE = r"""#!/bin/bash
echo "$*" >> "$FIXTURE/rehearse-update.log"
[[ ! -e $FIXTURE/cleanup-fails ]] || exit 1
rm -r -- "$2"
"""

REHEARSAL_KEY = r"""#!/bin/bash
echo "rehearsal-key $*" >> "$FIXTURE/calls.log"
case $1 in
    trust) mkdir -p "$7" ;;
    sign) echo 'rehearsal signature' > "$5/release-metadata.json.sig" ;;
esac
"""

# The workflow's admission, as asked before pushing a tag: refuses when the
# fixture says so, and otherwise says whether Actions would sign.
ADMIT = r"""#!/bin/bash
[[ $1 == admit ]] || exec "$(dirname "$0")/real-release-actions" "$@"
echo "release-actions $* public=$RELEASE_SIGNING_PUBLIC_KEY" >> "$FIXTURE/calls.log"
[[ ! -e $FIXTURE/admit-refuses ]] || { echo "release-actions: refused by the fixture" >&2; exit 1; }
echo "sign=$(cat "$FIXTURE/admit-sign" 2>/dev/null || echo true)" >> "$GITHUB_OUTPUT"
"""

# Exits with each line of land-statuses in turn, then 0.
LAND = r"""#!/bin/bash
echo "land-pr $*" >> "$FIXTURE/calls.log"
statuses=$FIXTURE/land-statuses
[[ -s $statuses ]] || exit 0
status=$(head -n1 "$statuses")
sed -i 1d "$statuses"
exit "$status"
"""

RECORD = r"""#!/bin/bash
echo "$(basename "$0") $*" >> "$FIXTURE/calls.log"
"""

# A commit's scripts/package-macos, run on the stand-in Mac from an export of
# the commit: it records how it was called and writes the three macOS files.
PACKAGE_MACOS = r"""#!/bin/bash
set -euo pipefail
[[ $1 == --output ]] || exit 98
root=$(cd "$(dirname "$0")/.." && pwd)
[[ $(pwd -P) == "$root" ]] || { echo "package-macos ran outside the source tree" >&2; exit 97; }
if [[ -n ${REQUIRE_PINNED_ZIG:-} ]]; then
    [[ $(zig) == pinned-zig ]]
fi
if [[ -n ${REQUIRE_FRESH_MACOS_SOURCE:-} ]]; then
    python3 -c 'import os, sys; assert os.stat(sys.argv[1]).st_mtime > int(os.environ["SOURCE_DATE_EPOCH"])' \
        "$root/Cargo.toml"
fi
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$root/Cargo.toml" | head -n1)
echo "package-macos $version epoch=$SOURCE_DATE_EPOCH target=$CARGO_TARGET_DIR git=$([[ -e $root/.git ]] && echo yes || echo no)" \
    >> "$FIXTURE/calls.log"
if [[ -p $FIXTURE/macos-started ]]; then
    printf 'started\n' > "$FIXTURE/macos-started"
fi
if [[ -p $FIXTURE/linux-streamed ]]; then
    read -r -t 15 streamed <> "$FIXTURE/linux-streamed"
    [[ $streamed == streamed ]]
fi
mkdir -p "$2" && cd "$2"
printf 'macOS archive %s\n' "$version" > "cagents-$version-aarch64-apple-darwin.tar.gz"
if [[ -f $root/macos-source-marker ]]; then
    cat "$root/macos-source-marker" >> "cagents-$version-aarch64-apple-darwin.tar.gz"
fi
printf "#!/bin/sh\nDEFAULT_REPOSITORY='CarsonBurke/cagents'\n" > install-macos.sh
payloads=("cagents-$version-aarch64-apple-darwin.tar.gz" install-macos.sh)
if [[ ${3:-} == --dmg ]]; then
    printf 'disk image fixture\n' > "Cagents-$version-arm64.dmg"
    cp "Cagents-$version-arm64.dmg" Cagents-arm64.dmg
    payloads+=("Cagents-$version-arm64.dmg" Cagents-arm64.dmg)
fi
sha256sum "${payloads[@]}" > SHA256SUMS-macos
[[ ! -e $FIXTURE/macos-damaged ]] || echo damaged >> install-macos.sh
"""

SIGN = r"""#!/bin/bash
echo "ssh-keygen $*" >> "$FIXTURE/calls.log"
[[ ! -e $FIXTURE/sign-fails ]] || exit 255
touch "${@: -1}.sig"
"""

# Logs its command, commit, protocol and archive, once it finds the commit.
FILE_LISTS = r"""#!/bin/bash
command=$1 repository=$3 commit=$5 protocol=$7 files=$9 archive=${10##*/}
git -C "$repository" cat-file -e "$commit" || exit 1
echo "release-files $command $commit $protocol $archive" >> "$FIXTURE/calls.log"
if [[ $command == make ]]; then
    for kind in files.json pieces; do echo "$kind" > "$files/${archive%.tar.gz}.$kind"; done
fi
"""


class ReleaseCut(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix="cagents-release-cut-",
                                                     dir=os.environ.get("TMPDIR", "/var/tmp"))
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.home = self.root / "home"
        self.repo = self.home / "repo"
        self.host = self.root / "host"
        self.bin = self.root / "bin"
        for directory in (self.repo / "scripts", self.bin, self.host / "repo/scripts",
                          self.host / ".local/state/cagents-prebuilt/bundles",
                          self.root / "waiting"):
            directory.mkdir(parents=True)
        for name, text in (("ssh", SSH), ("scp", SCP), ("gh", GH), ("ssh-keygen", SIGN), ("cargo", CARGO)):
            self.tool(self.bin / name, text)
        self.tool(self.host / "repo/scripts/prebuild-release", PREBUILD)
        self.tool(self.host / "repo/scripts/main-build-sentinel", SENTINEL)
        # The repository: the release scripts under test, and stand-ins for
        # what they hand on to.
        for name in ("release", "release-ship.sh", "release-github-tags.sh", "release-metadata", "release-canary",
                     "check-update-sources", "protocol_contract_source.py"):
            shutil.copy2(ROOT / "scripts" / name, self.repo / "scripts" / name)
        shutil.copy2(ROOT / "scripts/release-actions", self.repo / "scripts/real-release-actions")
        self.tool(self.repo / "scripts/publish-release", PUBLISH)
        self.tool(self.repo / "scripts/land-pr", LAND)
        self.tool(self.repo / "scripts/prove-update", PROVE)
        self.tool(self.repo / "scripts/rehearsal-key", REHEARSAL_KEY)
        self.tool(self.repo / "scripts/rehearse-update", REHEARSE_UPDATE)
        self.tool(self.repo / "scripts/release-actions", ADMIT)
        # As the repository's own, which ignores what Python caches beside the scripts.
        (self.repo / ".gitignore").write_text(".worktrees/\n__pycache__/\n")
        lock = ["version = 4\n"]
        for name, manifest in (("cagents", "Cargo.toml"), ("cagents-cli", "crates/cagents-cli/Cargo.toml"),
                               ("cagents-host", "crates/cagents-host/Cargo.toml"),
                               ("cagents-ui", "crates/cagents-ui/Cargo.toml"),
                               ("ceditor", "crates/ceditor/Cargo.toml"),
                               ("cagents-dictate", "crates/cagents-dictate/Cargo.toml"),
                               ("cagents-browser", "crates/cagents-browser/Cargo.toml")):
            path = self.repo / manifest
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(f'[package]\nname = "{name}"\nversion = "0.2.3"\n')
            lock.append(f'\n[[package]]\nname = "{name}"\nversion = "0.2.3"\n')
        (self.repo / "Cargo.lock").write_text("".join(lock))
        # Builds of every release check for signed updates from protocol 9.
        (self.repo / "src/update").mkdir(parents=True)
        (self.repo / "src/update/release-keys.pub").write_text("# Release keys.\n")
        self.write_sources(9)
        self.git("init", "-q", "-b", "main")
        self.git("config", "user.email", "fixture@example.invalid")
        self.git("config", "user.name", "fixture")
        self.base = self.commit("chore(release): set version 0.2.3")
        self.git("tag", "-a", "v0.2.3", "-m", "v0.2.3")
        self.set_version("0.2.4")
        self.bump = self.commit("chore(release): start 0.2.4 after v0.2.3")
        self.feature = self.commit("feat(chat): something people asked for")
        self.fix = self.commit("fix(terminal): something that broke")
        self.origin = self.root / "origin.git"
        subprocess.run(["git", "init", "-q", "--bare", str(self.origin)], check=True)
        self.git("remote", "add", "origin", str(self.origin))
        self.git("push", "-q", "origin", "main", "v0.2.3")
        # The host's checkout of the same repository.
        host = self.host / "repo"
        self.git("init", "-q", cwd=host)
        self.git("remote", "add", "origin", str(self.origin), cwd=host)
        self.git("fetch", "-q", "origin", cwd=host)
        self.bundles = []
        self.write_status()
        # The stand-in host only sees system tools and the executables its fixture supplies.
        self.env = {key: value for key, value in os.environ.items() if not key.startswith(("CAGENTS_", "GIT_", "GITHUB_"))} | {
            "HOME": str(self.home), "FIXTURE": str(self.root), "PATH": f"{self.bin}:/usr/bin:/bin",
            "CAGENTS_RELEASE_BUNDLES": str(self.root / "bundles"), "XDG_STATE_HOME": str(self.home / ".state"),
            "CAGENTS_RELEASE_POLL_SECONDS": "0"}

    def tool(self, path, text):
        path.write_text(text)
        path.chmod(0o755)

    def write_sources(self, protocol, released=(), retired=()):
        """The daemon protocol and the live-update source decisions of the next commit."""
        ipc = self.repo / "src/terminal/ipc.rs"
        ipc.parent.mkdir(parents=True, exist_ok=True)
        ipc.write_text(f"pub const PROTOCOL_VERSION: u16 = {protocol};\n")
        (self.repo / "src/update/source.rs").write_text(
            "pub(crate) const RELEASED_SOURCES: &[ReleasedSource] = &[\n"
            + "".join(f'    ReleasedSource {{ protocol: {value}, release: "fixture" }},\n' for value in released)
            + "];\npub(crate) const RETIRED_SOURCES: &[(u16, &str)] = &[\n"
            + "".join(f'    ({value}, "fixture"),\n' for value in retired) + "];\n")

    def git(self, *args, cwd=None):
        return subprocess.run(["git", "-C", str(cwd or self.repo), *args], check=True, text=True,
                              capture_output=True).stdout.strip()

    def commit(self, message):
        self.git("add", ".")
        self.git("commit", "-q", "--allow-empty", "-m", message)
        return self.git("rev-parse", "HEAD")

    def missing_worktree(self, repository):
        """Somebody's worktree whose folder is gone, with staged work: its record holds the only trace of it."""
        folder = repository / ".worktrees/theirs"
        self.git("worktree", "add", "-q", "--detach", str(folder), "origin/main", cwd=repository)
        (folder / "staged").touch()
        self.git("add", "staged", cwd=folder)
        shutil.rmtree(folder)
        return repository / ".git/worktrees/theirs/index"

    def set_version(self, version):
        for path in [*self.repo.rglob("Cargo.toml"), self.repo / "Cargo.lock"]:
            lines = path.read_text().splitlines(keepends=True)
            path.write_text("".join(f'version = "{version}"\n' if line.startswith('version = "') else line
                                    for line in lines))

    def bundle(self, sha, passed=True, where=None, version="0.2.4"):
        """A bundle of `sha` as the host's prebuild keeps it."""
        dist = (where or self.host / ".local/state/cagents-prebuilt/bundles") / sha / "dist"
        dist.mkdir(parents=True)
        (dist / f"cagents-{version}-{TARGET}.tar.gz").write_bytes(b"archive of " + sha.encode())
        (dist / "install.sh").write_text("#!/bin/sh\n")
        subprocess.run(f"sha256sum cagents-{version}-{TARGET}.tar.gz install.sh > SHA256SUMS", shell=True,
                       cwd=dist, check=True)
        notes = self.root / "prebuilt-notes.md"
        notes.write_text("Prebuilt bundle; the release writes its notes.\n")
        subprocess.run([str(ROOT / "scripts/release-metadata"), "write", "--dir", str(dist), "--version", version,
                        "--source-commit", sha, "--protocol", "9", "--notes", str(notes)],
                       check=True, capture_output=True)
        self.verdict(sha, passed=passed)
        if where is None:
            self.bundles.append({"sha": sha, "version": version, "built_at": len(self.bundles)})
        self.write_status()
        return dist

    RUST_LANES = ("cli", "editor", "ui", "host", "dictate", "cef")

    def github_rust_run(self, sha, passed=True, *, lanes=None, status="completed", conclusion=None):
        runs_path = self.root / "rust-runs"
        existing = json.loads(runs_path.read_text())["workflow_runs"] if runs_path.exists() else []
        run_id = 1000 + len(existing) + 1
        if conclusion is None:
            conclusion = "success" if passed else "failure"
        existing.append({
            "id": run_id,
            "path": ".github/workflows/rust.yml",
            "event": "workflow_run",
            "status": status,
            "conclusion": conclusion,
            "head_branch": "main",
            "head_sha": sha,
            "display_title": f"Rust at {sha}",
            "html_url": f"https://github.com/CarsonBurke/cagents/actions/runs/{run_id}",
            "repository": {"id": 94},
            "head_repository": {"id": 94},
        })
        runs_path.write_text(json.dumps({"workflow_runs": existing}))
        lane_map = lanes if lanes is not None else dict.fromkeys(self.RUST_LANES, "success" if passed else "failure")
        (self.root / f"run-jobs-{run_id}").write_text(json.dumps({
            "jobs": [{"name": f"Rust {lane}", "status": "completed", "conclusion": ended}
                     for lane, ended in lane_map.items()]
        }))
        return run_id

    def verdict(self, sha, passed=True, *, reported_sha=None, outside_code=False, github=True):
        verdicts = self.host / ".local/state/cagents-main-sentinel/verdicts"
        verdicts.mkdir(parents=True, exist_ok=True)
        (verdicts / f"{sha}.json").write_text(json.dumps({
            "sha": reported_sha or sha, "passed": passed, "outside_code": outside_code,
        }))
        if github and reported_sha is None and not outside_code:
            self.github_rust_run(sha, passed=passed)

    def write_status(self, building=None):
        (self.root / "status.json").write_text(json.dumps(
            {"bundles": self.bundles, "building": building, "requested": [], "target": None, "failures": [],
             "state": {}}))

    def release(self, *args, stdin=""):
        return subprocess.run([str(self.repo / "scripts/release"), *args], cwd=self.repo, env=self.env,
                              input=stdin, capture_output=True, text=True, timeout=HANG_GUARD)

    def state(self, state):
        """v0.2.4's release on GitHub: a draft, a prerelease, or published and
        then the one everybody is offered."""
        (self.root / "release-state").write_text(state + "\n")
        if state == "published":
            (self.root / "published").write_text("v0.2.4\n")

    def log(self, name):
        path = self.root / name
        return path.read_text().splitlines() if path.exists() else []

    def prove_fails(self, *details):
        """Has the next proof report these failures."""
        (self.root / "prove-report").write_text(json.dumps({
            "failures": [{"kind": "terminal_lost", "area": "terminal", "detail": detail} for detail in details],
            "route": ["0.2.3", "0.2.4"], "draft_left": True, "restarted_ms": 1200}))
        (self.root / "prove-status").write_text("1")

    def test_cut_releases_the_newest_bundle_of_main_whose_tests_passed(self):
        self.bundle(self.feature)
        # Newer, but its tests failed; and one main does not contain.
        self.bundle(self.fix, passed=False)
        self.git("checkout", "-q", "-b", "side")
        side = self.commit("feat(side): never merged")
        self.git("checkout", "-q", "main")
        self.bundle(side)
        # Behind main, and with no terminal to ask: it names both choices.
        result = self.release("cut")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("1 commit(s) behind main", result.stdout)
        self.assertIn(f"--commit {self.feature}", result.stderr)
        self.assertFalse((self.root / "bundles/0.2.4").exists())
        result = self.release("cut", "--commit", self.feature, "--key", str(self.root / "key"))
        self.assertEqual(result.returncode, 0, result.stderr)
        bundle = self.root / "bundles/0.2.4"
        metadata = json.loads((bundle / "release-metadata.json").read_text())
        self.assertEqual((metadata["version"], metadata["source_commit"], metadata["protocol"]),
                         ("0.2.4", self.feature, 9))
        # Notes since the previous tag, not the prebuild's placeholder.
        self.assertIn("Something people asked for", metadata["notes"])
        self.assertNotIn("omething that broke", metadata["notes"])
        self.assertEqual(self.git("rev-parse", "v0.2.4^{commit}"), self.feature)
        self.assertTrue((bundle / "release-metadata.json.sig").exists())
        self.assertIn(f"ssh-keygen -Y sign -n cagents-release -f {self.root / 'key'} "
                      f"{bundle / 'release-metadata.json'}", self.log("calls.log"))
        self.assertEqual([line for line in self.log("prebuild.log") if line.split()[0] in ("pin", "unpin")],
                         [f"pin {self.feature}", f"unpin {self.feature}"] * 2)
        self.assertFalse((self.root / "bundles/0.2.4.partial").exists())

    def test_cut_signs_the_notes_it_prints_led_by_the_tagged_summary(self):
        (self.repo / "website").mkdir()
        (self.repo / "website/releases.json").write_text(json.dumps([{
            "tag": "v0.2.4", "date": "2026-01-02", "headline": "Share chats.", "new": ["Share a chat."]}]))
        summarized = self.commit("Summarize 0.2.4 for the website")
        self.git("push", "-q", "origin", "main")
        self.bundle(summarized)
        result = self.release("cut", "--key", str(self.root / "key"))
        self.assertEqual(result.returncode, 0, result.stderr)
        notes = json.loads((self.root / "bundles/0.2.4/release-metadata.json").read_text())["notes"]
        self.assertTrue(notes.startswith(
            "Share chats\\.\n\n### New\n- Share a chat\\.\n\n"
            "[Release notes for v0.2.4 on the website](https://cagents.carsonburke.com/releases/#v0.2.4)\n\n"
            "## Every change\n\n### New\n- Something people asked for\n\n### Fixed\n- Something that broke\n"), notes)
        printed = result.stdout.split(". Its notes:\n\n", 1)[1]
        self.assertTrue(printed.startswith("".join(f"  {line}\n" for line in notes.splitlines())),
                        printed)

    def test_a_summary_corrected_on_main_reaches_the_notes_of_a_commit_built_before_it(self):
        self.bundle(self.fix)
        (self.repo / "website").mkdir()
        (self.repo / "website/releases.json").write_text(json.dumps([{
            "tag": "v0.2.4", "date": "2026-01-02", "headline": "Share chats.", "new": ["Share a chat."]}]))
        self.commit("Summarize 0.2.4 for the website")
        self.git("push", "-q", "origin", "main")
        result = self.release("cut", "--commit", self.fix, "--key", str(self.root / "key"))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.git("rev-parse", "v0.2.4^{commit}"), self.fix)
        notes = json.loads((self.root / "bundles/0.2.4/release-metadata.json").read_text())["notes"]
        self.assertTrue(notes.startswith("Share chats\\.\n\n### New\n- Share a chat\\.\n"), notes)

    def test_the_notes_shown_for_a_commit_are_those_its_own_release_workflow_signs(self):
        workflow = self.repo / ".github/workflows/release.yml"
        workflow.parent.mkdir(parents=True)
        current = (ROOT / ".github/workflows/release.yml").read_text()
        asks_main = " --summaries-at refs/remotes/origin/main"
        self.assertEqual(current.count(asks_main), 1)
        workflow.write_text(current.replace(asks_main, ""))
        before = self.commit("feat(chat): built before the workflow asked main")
        workflow.write_text(current)
        after = self.commit("feat(chat): built since")
        (self.repo / "website").mkdir()
        (self.repo / "website/releases.json").write_text(json.dumps([{
            "tag": "v0.2.4", "date": "2026-01-02", "headline": "Share chats.", "new": ["Share a chat."]}]))
        self.commit("Summarize 0.2.4 for the website")
        self.git("push", "-q", "origin", "main")
        self.qualified({before: True, after: True})
        result = self.release("ship", "--dry-run", "--commit", before)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("Share chats", result.stdout)
        self.assertIn("website/releases.json at that commit has no summary of v0.2.4, so", result.stdout)
        self.assertIn("A summary corrected on main since does not reach these notes", result.stdout)
        result = self.release("ship", "--dry-run", "--commit", after)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("\n\n  Share chats.\n", result.stdout)
        self.assertNotIn("corrected on main since", result.stdout)
        # Nothing people notice came between that commit and the summary.
        self.assertNotIn("was written on main after", result.stdout)
        for sha, shown in ((before, False), (after, True)):
            result = self.release("cut", "--actions", "--commit", sha)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual("  Share chats" in result.stdout, shown)
            self.assertEqual("Their summary is the one in that commit" in result.stdout, not shown)
            self.git("tag", "-d", "v0.2.4")

    def test_ship_shows_what_a_commit_leaves_out_beside_a_summary_written_after_it(self):
        website = self.repo / "website/releases.json"
        workflow = self.repo / ".github/workflows/release.yml"
        for path in (website, workflow):
            path.parent.mkdir(parents=True)
        shutil.copy2(ROOT / ".github/workflows/release.yml", workflow)
        summary = [{"tag": "v0.2.4", "date": "2026-01-02", "headline": "Share chats.", "new": ["Share a chat."]}]
        website.write_text(json.dumps(summary))
        chosen = self.commit("feat(chat): share a chat")
        self.commit("perf(disk): write less to disk")
        self.git("push", "-q", "origin", "main")
        self.qualified({chosen: True})
        warned = "That summary was written on main after this commit."
        self.assertNotIn(warned, self.release("ship", "--dry-run").stdout)
        summary[0]["new"].append("It writes less to disk.")
        website.write_text(json.dumps(summary))
        self.commit("Summarize 0.2.4")
        self.git("push", "-q", "origin", "main")
        result = self.release("ship", "--dry-run")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertRegex(result.stdout, rf"  - It writes less to disk\.\n[^$]*{warned} Check that it names nothing the commit "
                                        r"leaves out:\n\n  ### Faster\n  - Write less to disk\n")

    def test_a_summary_that_cannot_be_signed_stops_a_release_before_its_tag_is_pushed(self):
        sha, _ = self.shippable()
        workflow = self.repo / ".github/workflows/release.yml"
        shutil.copy2(ROOT / ".github/workflows/release.yml", workflow)
        sha = self.commit("feat(chat): search")
        self.git("push", "-q", "origin", "main")
        self.qualified({sha: True})
        self.assertEqual(self.release("cut", "--actions", "--commit", sha).returncode, 0)
        tag = self.git("rev-parse", "v0.2.4")
        website = self.repo / "website/releases.json"
        entry = {"tag": "v0.2.4", "date": "2026-01-02", "headline": "Share chats.", "new": ["Share a chat."]}
        for text, reason in ((json.dumps([entry | {"headline": "x" * 70000}]).encode(), "is too long"),
                             (b'[{"tag": "\xff"}]', "can't decode byte 0xff"),
                             (json.dumps([entry | {"tag": "v0\n::error::"}]).encode(), "is not a stable vX.Y.Z tag")):
            website.write_bytes(text)
            self.commit("Summarize 0.2.4")
            self.git("push", "-q", "origin", "main")
            for command in (("ship", "--yes", "--commit", sha), ("publish", "0.2.4", "--actions", "--yes"),
                            ("cut", "--actions", "--commit", sha)):
                refused = self.release(*command)
                self.assertEqual(refused.returncode, 1, refused.stdout)
                self.assertIn(reason, refused.stderr)
        self.assertEqual(self.git("rev-parse", "v0.2.4"), tag)
        self.git("tag", "-d", "v0.2.4")
        self.assertEqual(self.release("cut", "--actions", "--commit", sha).returncode, 1)
        self.assertEqual(self.git("tag", "--list", "v0.2.4"), "")
        self.assertEqual(self.git("ls-remote", "--tags", "origin", "v0.2.4"), "")

    def after_a_nightly(self):
        """Main at 0.2.5 after the nightly v0.2.4, with a summary of each, and
        a bundle of its tip. Everybody is offered v0.2.3."""
        self.git("tag", "-a", "v0.2.4", "-m", "v0.2.4", self.feature)
        self.set_version("0.2.5")
        (self.repo / "website").mkdir()
        (self.repo / "website/releases.json").write_text(json.dumps([
            {"tag": "v0.2.5", "date": "2026-01-03", "headline": "Search chats.", "new": ["Search a chat."]},
            {"tag": "v0.2.4", "date": "2026-01-02", "headline": "Share chats.", "new": ["Share a chat."]}]))
        workflow = self.repo / ".github/workflows/release.yml"
        workflow.parent.mkdir(parents=True)
        shutil.copy2(ROOT / ".github/workflows/release.yml", workflow)
        tip = self.commit("feat(chat): search")
        self.git("push", "-q", "origin", "main", "v0.2.4")
        self.bundle(tip, version="0.2.5")
        self.github_releases(("0.2.4", "nightly"), ("0.2.3", "offered"), latest="0.2.3")
        return tip

    def tag_message(self, tag):
        return self.git("for-each-ref", "--format=%(contents)", f"refs/tags/{tag}").strip()

    def test_the_notes_start_at_the_newest_release_everybody_is_offered(self):
        tip = self.after_a_nightly()
        def cut(*args):
            result = self.release("cut", *args)
            self.assertEqual(result.returncode, 0, result.stderr)
            return json.loads((self.root / "bundles/0.2.5/release-metadata.json").read_text())["notes"]

        def written_again():
            # As the release workflow writes them, from the tag alone.
            return subprocess.run([str(ROOT / "scripts/release-metadata"), "notes", "--repository", str(self.repo),
                                   "--version", "0.2.5", "--to", tip], check=True, capture_output=True, text=True).stdout

        notes = cut()
        for text in ("Search chats", "## From v0.2.4\n\nShare chats", "- Search\n", "- Something people asked for\n",
                     "- Something that broke\n"):
            self.assertIn(text, notes)
        self.assertEqual(self.tag_message("v0.2.5"), "v0.2.5\n\nNotes-since: v0.2.3")
        self.assertEqual(written_again(), notes)
        # Offered to everybody before the version is cut again, v0.2.4 is the start.
        self.github_releases(("0.2.4", "offered"), ("0.2.3", "offered"), latest="0.2.4")
        self.assertEqual(written_again(), notes)
        newer = cut()
        self.assertEqual(self.tag_message("v0.2.5"), "v0.2.5\n\nNotes-since: v0.2.4")
        self.assertNotIn("Share chats", newer)
        self.assertNotIn("Something people asked for", newer)
        self.assertEqual(written_again(), newer)
        # On origin the tag says so for good, whatever becomes of v0.2.4.
        self.git("push", "-q", "origin", "v0.2.5")
        self.github_releases(("0.2.4", "taken back"), ("0.2.3", "offered"), latest="0.2.3")
        self.assertEqual(cut("--commit", tip), newer)
        self.assertEqual(self.tag_message("v0.2.5"), "v0.2.5\n\nNotes-since: v0.2.4")

    def test_the_notes_pass_over_a_release_that_was_taken_back(self):
        self.after_a_nightly()
        self.github_releases(("0.2.4", "taken back"), ("0.2.3", "offered"), latest="0.2.3")
        result = self.release("cut", "--actions")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.tag_message("v0.2.5"), "v0.2.5\n\nNotes-since: v0.2.3")
        self.assertIn("  ## From v0.2.4\n", result.stdout)

    def test_the_first_release_has_notes_from_the_beginning(self):
        self.after_a_nightly()
        self.github_releases(("0.2.4", "nightly"), latest=None)
        self.assertEqual(self.release("cut", "--actions").returncode, 0)
        self.assertEqual(self.tag_message("v0.2.5"), "v0.2.5\n\nNotes-since: none")

    def test_nothing_is_tagged_while_github_cannot_say_what_everybody_is_offered(self):
        self.after_a_nightly()
        (self.root / "releases-fail").touch()
        for options in ((), ("--actions",)):
            with self.subTest(options=options):
                result = self.release("cut", *options)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("cannot read on GitHub which release everybody is offered, after which the notes of "
                              "v0.2.5 start; run the same command again", result.stderr)
                self.assertEqual(self.git("tag", "--list", "v0.2.5"), "")
                self.assertFalse((self.root / "bundles/0.2.5").exists())

    def test_a_tag_made_by_hand_says_where_its_notes_start_before_it_is_built(self):
        tip = self.after_a_nightly()
        self.git("tag", "-a", "v0.2.5", "-m", "v0.2.5", tip)
        notes = self.root / "given.md"
        notes.write_text("Given notes.\n")
        # The stand-in host builds nothing; the tag is made before it is asked to.
        self.release("build", "0.2.5", "--notes", str(notes))
        self.assertEqual(self.tag_message("v0.2.5"), "v0.2.5\n\nNotes-since: v0.2.3")
        self.assertEqual(self.git("rev-parse", "v0.2.5^{commit}"), tip)

    def test_ship_shows_the_notes_since_the_newest_release_everybody_is_offered(self):
        tip = self.after_a_nightly()
        self.qualified({tip: True})
        result = self.release("ship", "--dry-run")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Its notes start after v0.2.3, the newest release that everybody is offered.\n", result.stdout)
        self.assertIn("Its notes, over the list of its 3 changes:\n\n  Search chats.\n", result.stdout)
        self.assertIn("\n  ## From v0.2.4\n\n  Share chats.\n", result.stdout)
        self.assertNotIn("has no summary of", result.stdout)
        # What it lacks is its own summary, though a nightly's is there.
        path = self.repo / "website/releases.json"
        path.write_text(json.dumps(json.loads(path.read_text())[1:]))
        tip = self.commit("Drop the summary")
        self.git("push", "-q", "origin", "main")
        self.qualified({tip: True})
        result = self.release("ship", "--dry-run")
        self.assertIn("\n  ## From v0.2.4\n\n  Share chats.\n", result.stdout)
        self.assertIn("website/releases.json on main has no summary of v0.2.5 itself.", result.stdout)

    def test_a_bundle_changed_after_it_was_built_is_refused(self):
        dist = self.bundle(self.fix)
        (dist / "install.sh").write_text("#!/bin/sh\nsomething else\n")
        result = self.release("cut")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("does not match what was built", result.stderr)
        self.assertFalse((self.root / "bundles/0.2.4").exists())
        self.assertIn(f"unpin {self.fix}", self.log("prebuild.log"))
        self.assertEqual(self.git("tag", "--list", "v0.2.4"), "")

    def test_cut_only_attaches_prepared_android_assets_for_its_source(self):
        self.set_version("0.2.5")
        shutil.copy2(ROOT / "scripts/package-android", self.repo / "scripts/package-android")
        commit = self.commit("feat(android): package the companion APK")
        self.git("push", "-q", "origin", "main")
        self.bundle(commit, version="0.2.5")
        assets = self.root / "android-assets"
        assets.mkdir()
        apk, alias = "cagents-android-0.2.5.apk", "cagents-android.apk"
        content = b"fixture APK"
        for name in (apk, alias):
            (assets / name).write_bytes(content)
        sha = hashlib.sha256(content).hexdigest()
        manifest = f"{sha}  {apk}\n{sha}  {alias}\n"
        (assets / "SHA256SUMS-android").write_text(manifest)
        receipt = assets / "android-build-receipt"
        manifest_hash = hashlib.sha256(manifest.encode()).hexdigest()
        receipt.write_text(f"{self.fix}\n{manifest_hash}\n")
        args = ("cut", "--commit", commit, "--android-assets", str(assets))
        refused = self.release(*args)
        self.assertIn("receipt does not match", refused.stderr)
        self.assertEqual(self.git("tag", "--list", "v0.2.5"), "")
        self.assertFalse((self.root / "bundles/0.2.5").exists())

        receipt.write_text(f"{commit}\n{manifest_hash}\n")
        fingerprint = "a" * 64
        self.env["CAGENTS_ANDROID_BUILD_TOOLS"] = str(self.bin)
        self.env["CAGENTS_ANDROID_SIGNER_SHA256"] = fingerprint
        self.tool(self.bin / "aapt", "#!/bin/sh\n"
                  "echo \"package: name='dev.cagents.mobile' versionCode='2005' versionName='0.2.5'\"\n")
        self.tool(self.bin / "apksigner", "#!/bin/sh\n"
                  f"echo 'Signer #1 certificate SHA-256 digest: {fingerprint}'\n")
        result = self.release(*args)
        self.assertEqual(result.returncode, 0, result.stderr)
        bundle = self.root / "bundles/0.2.5"
        metadata = json.loads((bundle / "release-metadata.json").read_text())
        self.assertEqual(metadata["source_commit"], commit)
        self.assertEqual(metadata["assets"][apk], metadata["assets"][alias])
        self.assertIn("SHA256SUMS-android", metadata["assets"])
        self.assertFalse((bundle / receipt.name).exists())
        self.assertEqual(self.git("rev-parse", "v0.2.5^{commit}"), commit)

    def test_cut_adds_file_lists_and_pieces_from_0_2_20_on_before_it_signs(self):
        self.set_version("0.2.20")
        # tests/release_files.py exercises the tool itself.
        self.tool(self.repo / "scripts/release-files", FILE_LISTS)
        commit = self.commit("feat(update): fetch only what changed")
        self.git("push", "-q", "origin", "main")
        self.bundle(commit, version="0.2.20")
        result = self.release("cut", "--key", str(self.root / "key"))
        self.assertEqual(result.returncode, 0, result.stderr)
        bundle = self.root / "bundles/0.2.20"
        metadata = json.loads((bundle / "release-metadata.json").read_text())
        for name in (f"cagents-0.2.20-{TARGET}.files.json", f"cagents-0.2.20-{TARGET}.pieces"):
            self.assertEqual(metadata["assets"][name]["sha256"], hashlib.sha256((bundle / name).read_bytes()).hexdigest())
        calls = [line for line in self.log("calls.log") if line.startswith(("release-files", "ssh-keygen"))]
        self.assertEqual(calls[:2], [f"release-files {command} {commit} 9 cagents-0.2.20-{TARGET}.tar.gz"
                                     for command in ("make", "check")])
        self.assertTrue(calls[2].startswith("ssh-keygen "), calls)
        self.assertEqual(len(calls), 3)

    def test_a_release_whose_pieces_fail_their_check_is_not_signed(self):
        self.set_version("0.2.20")
        self.tool(self.repo / "scripts/release-files", FILE_LISTS + "[[ $1 == make ]]\n")
        commit = self.commit("feat(update): fetch only what changed")
        self.git("push", "-q", "origin", "main")
        self.bundle(commit, version="0.2.20")
        self.assertNotEqual(self.release("cut", "--key", str(self.root / "key")).returncode, 0)
        self.assertFalse(any(line.startswith("ssh-keygen ") for line in self.log("calls.log")))
        self.assertFalse((self.root / "bundles/0.2.20").exists())
        self.assertEqual(self.git("tag", "--list", "v0.2.20"), "")

    def test_actions_cut_refuses_prepared_android_assets(self):
        result = self.release("cut", "--actions", "--android-assets", "/fixture")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("--android-assets is for local cut and build", result.stderr)
        self.assertEqual(self.log("prebuild.log"), [])

    def test_wait_prebuilds_the_tip_and_requires_its_tests(self):
        self.bundle(self.feature)
        self.bundle(self.fix, where=self.root / "waiting")
        result = self.release("cut", "--wait")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"request {self.fix}", self.log("prebuild.log"))
        self.assertIn(f"wait {self.fix}", self.log("prebuild.log"))
        self.assertTrue(any(f"--require-tests {self.fix}" in line for line in self.log("sentinel.log")))
        self.assertEqual(json.loads((self.root / "bundles/0.2.4/release-metadata.json").read_text())
                         ["source_commit"], self.fix)

    def test_wait_prepares_macos_while_the_tested_tip_packages_on_linux(self):
        self.bundle(self.feature)
        self.tool(self.repo / "scripts/package-macos", PACKAGE_MACOS)
        tip = self.commit("feat(release): package macOS")
        self.git("push", "-q", "origin", "main")
        self.bundle(tip, where=self.root / "waiting")
        os.mkfifo(self.root / "macos-started")
        os.mkfifo(self.root / "linux-streamed")

        result = self.release("cut", "--wait", "--macos-host", "mac", "--key", "fixture-key")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"Using the prepared macOS release of {tip}.", result.stdout)
        self.assertTrue(any(f"--require-tests {tip}" in line for line in self.log("sentinel.log")))
        self.assertEqual(sum(line.startswith("package-macos ") for line in self.log("calls.log")), 1)
        bundle = self.root / "bundles/0.2.4"
        metadata = json.loads((bundle / "release-metadata.json").read_text())
        self.assertEqual(metadata["source_commit"], tip)
        self.assertIn("cagents-0.2.4-aarch64-apple-darwin.tar.gz", metadata["assets"])
        self.assertTrue((bundle / "release-metadata.json.sig").is_file())
        self.assertEqual(self.git("rev-parse", "v0.2.4^{commit}"), tip)
        self.assertFalse((self.host / f".local/state/cagents-prebuilt/bundles/{tip}").exists())
        self.assertEqual(list((self.host / ".local/state/cagents-prebuilt").glob(".cut.*")), [])
        self.assertEqual(list((self.root / "bundles").glob(".linux-cut.*")), [])

    def test_wait_does_not_tag_or_sign_if_linux_packaging_fails_after_tests(self):
        self.tool(self.repo / "scripts/package-macos", PACKAGE_MACOS)
        tip = self.commit("feat(release): package macOS")
        self.git("push", "-q", "origin", "main")
        self.bundle(tip, where=self.root / "waiting")
        os.mkfifo(self.root / "macos-started")
        (self.root / "linux-package-failed").touch()

        result = self.release("cut", "--wait", "--macos-host", "mac", "--key", "fixture-key")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"no bundle of {tip}", result.stderr)
        self.assertTrue((self.root / f"bundles/.prepared-macos/mac/0.2.4/{tip}/receipt").is_file())
        self.assertFalse(any(line.startswith("ssh-keygen ") for line in self.log("calls.log")))
        self.assertEqual(self.git("tag", "--list", "v0.2.4"), "")

    def test_wait_does_not_start_macos_early_for_an_unavailable_verdict(self):
        self.tool(self.repo / "scripts/package-macos", PACKAGE_MACOS)
        tip = self.commit("feat(release): package macOS")
        self.git("push", "-q", "origin", "main")
        (self.root / "sentinel-status").write_text("3")
        os.mkfifo(self.root / "wait-ready")
        os.mkfifo(self.root / "wait-release")

        result = self.release("cut", "--wait", "--macos-host", "mac")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("no verdict (status 3)", result.stderr)
        self.assertTrue(any(f"--require-tests {tip}" in line for line in self.log("sentinel.log")))
        self.assertTrue((self.root / "wait-cancelled").exists())
        self.assertFalse(any(line.startswith("package-macos ") for line in self.log("calls.log")))
        self.assertEqual(self.git("tag", "--list", "v0.2.4"), "")

    def test_wait_stops_when_the_tips_tests_fail(self):
        self.bundle(self.fix, where=self.root / "waiting")
        (self.root / "sentinel-status").write_text("1")
        result = self.release("cut", "--wait")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("fails its tests", result.stderr)
        self.assertFalse((self.root / "bundles/0.2.4").exists())

    def test_wait_stops_when_testing_cannot_produce_a_verdict(self):
        (self.root / "sentinel-status").write_text("3")
        os.mkfifo(self.root / "wait-ready")
        os.mkfifo(self.root / "wait-release")
        result = self.release("cut", "--wait")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("no verdict (status 3)", result.stderr)
        self.assertTrue((self.root / "wait-cancelled").exists())
        self.assertFalse((self.root / "bundles/0.2.4").exists())
        self.assertEqual(self.git("tag", "--list", "v0.2.4"), "")

    def test_without_a_bundle_or_a_terminal_it_says_to_wait(self):
        result = self.release("cut")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("run with --wait", result.stderr)

    def test_a_version_already_tagged_on_origin_is_refused(self):
        self.bundle(self.feature)
        self.bundle(self.fix, where=self.root / "waiting")
        self.git("tag", "-a", "v0.2.4", "-m", "v0.2.4", self.feature)
        self.git("push", "-q", "origin", "v0.2.4")
        # The released version's bundle is no candidate...
        result = self.release("cut")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("no bundle of main", result.stderr)
        # ...and the tip, which declares it too, needs main's bump.
        self.state("prerelease")
        result = self.release("cut", "--wait")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("version bump first", result.stderr)
        self.assertFalse((self.root / "bundles/0.2.4").exists())

    def test_bundles_of_a_released_version_are_passed_over_for_the_next(self):
        self.git("tag", "-a", "v0.2.4", "-m", "v0.2.4", self.feature)
        self.git("push", "-q", "origin", "v0.2.4")
        self.set_version("0.2.5")
        bump = self.commit("chore(release): start 0.2.5 after v0.2.4")
        self.git("push", "-q", "origin", "main")
        self.bundle(bump, version="0.2.5")
        # Newer than the bump's bundle, but of the released version.
        self.bundles.append({"sha": self.fix, "version": "0.2.4", "built_at": 99})
        self.bundle(self.fix, where=self.root / "elsewhere")
        result = self.release("cut")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.git("rev-parse", "v0.2.5^{commit}"), bump)

    def test_a_commit_off_main_is_refused(self):
        self.git("checkout", "-q", "-b", "side")
        side = self.commit("feat(side): never merged")
        self.git("checkout", "-q", "main")
        self.bundle(side)
        result = self.release("cut", "--commit", side)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("is not on main", result.stderr)

    def test_an_unpublished_cut_is_replaced_by_a_newer_one(self):
        self.bundle(self.feature)
        self.bundle(self.fix)
        self.assertEqual(self.release("cut", "--commit", self.feature).returncode, 0)
        self.assertEqual(self.git("rev-parse", "v0.2.4^{commit}"), self.feature)
        result = self.release("cut")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Replacing the unpublished cut of v0.2.4", result.stdout)
        self.assertEqual(self.git("rev-parse", "v0.2.4^{commit}"), self.fix)
        self.assertEqual(json.loads((self.root / "bundles/0.2.4/release-metadata.json").read_text())
                         ["source_commit"], self.fix)

    def test_a_failed_signature_says_how_to_sign(self):
        self.bundle(self.fix)
        (self.root / "sign-fails").touch()
        result = self.release("cut", "--key", str(self.root / "key"))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("cut but not signed", result.stderr)
        self.assertIn(f"ssh-keygen -Y sign -n cagents-release -f {self.root / 'key'}", result.stderr)
        self.assertIn(f"unpin {self.fix}", self.log("prebuild.log"))

    def test_an_evicted_bundle_is_reported(self):
        self.bundle(self.fix)
        (self.root / "pin-fails").touch()
        result = self.release("cut")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("may have been evicted", result.stderr)
        self.assertFalse((self.root / "bundles/0.2.4").exists())

    def cut_signed(self):
        self.bundle(self.fix)
        result = self.release("cut", "--key", str(self.root / "key"))
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_rehearse_updates_the_published_release_to_the_cut_with_the_cut_commits_harness(self):
        self.cut_signed()
        self.commit("test: move the operator's checkout on")
        self.git("push", "-q", "origin", "main")
        result = self.release("rehearse", "0.2.4")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Rehearsing the update from 0.2.3 to 0.2.4 on ", result.stdout)
        self.assertNotIn("isn't signed", result.stdout)
        self.assertIn("prove-update: at work", result.stdout)
        self.assertRegex(result.stdout, r"Rehearsed 0\.2\.3 to 0\.2\.4 in \d+ min \d+ s")
        harness = self.host / "repo/.worktrees/.rehearse-release"
        cache = self.host / ".cache/cagents-release-rehearsal"
        feed = cache / "feed-0.2.4"
        self.assertEqual(self.log("prove.log"), [
            f"{harness}/scripts/prove-update --install {cache}/0.2.3 --feed {feed} --windows --button --app --restart "
            f"--providers codex --keep --report {cache}/failed-0.2.4/report.json"])
        self.assertEqual(self.log("prove-heads.log"), [self.fix])
        # The feed the published build read offered the signed cut, with its own bytes, not the host's store.
        self.assertIn(f"feed {feed} offers v0.2.4", self.log("prove-feed.log"))
        self.assertEqual((self.root / "proved-archive").read_bytes(),
                         (self.root / f"bundles/0.2.4/cagents-0.2.4-{TARGET}.tar.gz").read_bytes())
        self.assertFalse(any(line.startswith("rehearsal-key") for line in self.log("calls.log")))
        # Only the published release and the report stay.
        self.assertEqual(sorted(path.name for path in cache.iterdir()), ["0.2.3", "lock", "passed-0.2.4.txt"])
        self.assertIn('"failures": []', (cache / "passed-0.2.4.txt").read_text())
        self.assertFalse(harness.exists())
        # The published release is fetched once and kept.
        self.assertEqual(sum(line.startswith("release download") for line in self.log("gh.log")), 1)
        self.assertEqual(self.release("rehearse", "0.2.4").returncode, 0)
        self.assertEqual(sum(line.startswith("release download") for line in self.log("gh.log")), 1)

    def test_a_rehearsal_drops_only_its_own_record_of_a_missing_harness(self):
        self.cut_signed()
        self.git("push", "-q", "origin", "main")
        host = self.host / "repo"
        harness = host / ".worktrees/.rehearse-release"
        self.git("worktree", "add", "-q", "--detach", str(harness), "origin/main", cwd=host)
        shutil.rmtree(harness)
        theirs = self.missing_worktree(host)
        result = self.release("rehearse", "0.2.4")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.log("prove-heads.log"), [self.fix])
        self.assertTrue(theirs.exists())

    def test_a_stray_directory_where_the_harness_goes_is_replaced(self):
        self.cut_signed()
        # Git must not walk out of it.
        stray = self.host / "repo/.worktrees/.rehearse-release"
        stray.mkdir(parents=True)
        (stray / "leftover").touch()
        self.prove_fails("gone")
        self.assertNotEqual(self.release("rehearse", "0.2.4").returncode, 0)
        self.assertEqual(self.git("rev-parse", "HEAD", cwd=stray), self.fix)
        self.assertFalse((stray / "leftover").exists())

    def test_an_earlier_failed_rehearsal_is_replaced_with_the_private_user_it_kept(self):
        self.cut_signed()
        failed = self.host / ".cache/cagents-release-rehearsal/failed-0.2.4"
        failed.mkdir(parents=True)
        private = Path(tempfile.mkdtemp(prefix="ti", dir="/var/tmp"))
        self.addCleanup(shutil.rmtree, private, True)
        other = self.root / "not-a-private-user"
        other.mkdir()
        for root in (private, other):
            failed.mkdir(exist_ok=True)
            (failed / "report.json").write_text(json.dumps({"root": str(root)}))
            result = self.release("rehearse", "0.2.4")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertFalse(failed.exists())
        self.assertFalse(private.exists())
        self.assertTrue(other.exists())

    def test_what_a_killed_rehearsal_left_running_is_ended_and_removed(self):
        self.cut_signed()
        failed = self.host / ".cache/cagents-release-rehearsal/failed-0.2.4"
        failed.mkdir(parents=True)
        private = Path(tempfile.mkdtemp(prefix="ti", dir="/var/tmp"))
        self.addCleanup(shutil.rmtree, private, True)
        (private / ".rehearse-update").write_text(f"{private}\n")
        (failed / "output.txt").write_text(f"prove-update: root={private}\n")
        (self.root / "cleanup-fails").touch()
        refused = self.release("rehearse", "0.2.4")
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn(f"whose private user is in {private}", refused.stderr)
        self.assertTrue(failed.exists())
        self.assertEqual(self.log("prove.log"), [])
        (self.root / "cleanup-fails").unlink()
        result = self.release("rehearse", "0.2.4")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.log("rehearse-update.log"), [f"--root {private} cleanup"] * 2)
        self.assertFalse(private.exists())

    def test_a_harness_from_before_the_checks_says_how_to_use_another(self):
        self.tool(self.repo / "scripts/prove-update", PROVE.replace("--app", "--windows"))
        self.fix = self.commit("test: an older harness")
        self.git("push", "-q", "origin", "main")
        self.cut_signed()
        refused = self.release("rehearse", "0.2.4")
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn("scripts/release rehearse 0.2.4 --from-draft --harness SHA", refused.stderr)
        self.assertEqual(self.log("prove.log"), [])

    def test_a_proof_that_does_not_say_it_went_all_the_way_is_no_pass(self):
        self.cut_signed()
        passing = {"failures": [], "route": ["0.2.3", "0.2.4"], "draft_left": True, "restarted_ms": 1200,
                   "app": [{"part": "window"}], "github_bytes": 9, "legs": [{"way": "by itself"}]}
        for change in ({"failures": [{"kind": "lost", "area": "chat", "detail": "gone"}]}, {"route": ["0.2.3", "0.2.3"]},
                       {"draft_left": False}, {"restarted_ms": None}, {"app": []}, {"github_bytes": 0}, None):
            with self.subTest(change=change):
                (self.root / "prove-report").write_text("" if change is None else json.dumps(passing | change))
                result = self.release("rehearse", "0.2.4")
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("did not pass", result.stderr)
                self.assertFalse((self.host / ".cache/cagents-release-rehearsal/passed-0.2.4.txt").exists())

    def test_the_rehearsal_deadline_includes_checking_origin(self):
        release = self.repo / "scripts/release"
        release.write_text(release.read_text().replace("REHEARSAL_SECONDS=7200", "REHEARSAL_SECONDS=2"))
        self.tool(self.bin / "git", r"""#!/bin/bash
if [[ " $* " == *" ls-remote "* ]]; then
    # This git holds the output pipe open even after its shell exits on TERM.
    trap "" TERM
    touch "$FIXTURE/started-check"
    sleep 8
    touch "$FIXTURE/outlived-the-timeout"
    exit 1
fi
exec /usr/bin/git "$@"
""")
        result = self.release("rehearse", "0.2.4")
        self.assertTrue((self.root / "started-check").exists(), result.stderr)
        self.assertEqual(result.returncode, 124, result.stderr)
        self.assertIn("rehearsal timed out", result.stderr)
        self.assertFalse((self.root / "outlived-the-timeout").exists())
        self.assertFalse((self.root / "ssh.log").exists())

    def test_the_host_times_out_the_draft_download_without_the_clients_help(self):
        self.drafted()
        self.tool(self.bin / "timeout", r"""#!/bin/bash
[[ $1 == --verbose && $2 == --kill-after=120 && $3 -gt 0 && $3 -le 7200 ]] || exit 99
shift 3
exec /usr/bin/timeout --verbose --kill-after=2 2 "$@"
""")
        self.tool(self.bin / "gh", r"""#!/bin/bash
if [[ $1 == release && $2 == download && $3 == v0.2.4 ]]; then
    touch "$FIXTURE/started-download"
    exec sleep 60
fi
""" + GH)
        result = self.release("rehearse", "0.2.4", "--from-draft")
        self.assertTrue((self.root / "started-download").exists(), result.stderr)
        self.assertEqual(result.returncode, 124, result.stderr)
        self.assertIn("rehearsal timed out on", result.stderr)
        cache = self.host / ".cache/cagents-release-rehearsal"
        self.assertFalse(any(cache.glob("incoming-*")))
        self.assertFalse((cache / "passed-0.2.4.txt").exists())

    def test_an_interrupt_stops_the_hosts_run_and_frees_its_lock(self):
        self.cut_signed()
        (self.root / "prove-hangs").touch()
        release = subprocess.Popen([str(self.repo / "scripts/release"), "rehearse", "0.2.4"], cwd=self.repo,
                                   env=self.env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                   stderr=subprocess.PIPE, text=True, start_new_session=True)
        self.addCleanup(release.kill)
        deadline = time.monotonic() + HANG_GUARD
        while not (self.root / "prove-running").exists():
            self.assertIsNone(release.poll(), release.stderr.read() if release.poll() is not None else "")
            self.assertLess(time.monotonic(), deadline)
            time.sleep(0.1)
        # Ctrl-C reaches the terminal's foreground group: here, and the ssh client.
        os.killpg(release.pid, signal.SIGINT)
        _, stderr = release.communicate(timeout=HANG_GUARD)
        self.assertEqual(release.returncode, 130, stderr)
        self.assertIn("Stopping the rehearsal", stderr)
        deadline = time.monotonic() + 30
        while not (self.root / "prove-stopped").exists():
            self.assertLess(time.monotonic(), deadline, "the host's harness was never stopped")
            time.sleep(0.1)
        cache = self.host / ".cache/cagents-release-rehearsal"
        while any(path.name.startswith("incoming-") for path in cache.iterdir()):
            self.assertLess(time.monotonic(), deadline, "the host kept the interrupted run's files")
            time.sleep(0.1)
        self.assertFalse((cache / "passed-0.2.4.txt").exists())
        (self.root / "prove-hangs").unlink()
        self.assertEqual(self.release("rehearse", "0.2.4").returncode, 0)

    def test_an_unsigned_cut_is_taken_with_the_hosts_own_key(self):
        self.bundle(self.fix)
        self.assertEqual(self.release("cut").returncode, 0)
        result = self.release("rehearse", "0.2.4")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("0.2.4 isn't signed", result.stdout)
        cache = self.host / ".cache/cagents-release-rehearsal"
        self.assertEqual([line for line in self.log("calls.log") if line.startswith("rehearsal-key")], [
            f"rehearsal-key trust --key {cache}/key/rehearsal --release {cache}/0.2.3 --output {cache}/trusting-0.2.3",
            f"rehearsal-key sign --key {cache}/key/rehearsal --dir {cache}/cut-0.2.4"])
        run, = self.log("prove.log")
        self.assertIn(f"--install {cache}/trusting-0.2.3 ", run)
        # The signature is the host's copy's alone.
        self.assertFalse((self.root / "bundles/0.2.4/release-metadata.json.sig").exists())
        self.assertIn("--from-draft is for rehearse", self.release("publish", "0.2.4", "--from-draft").stderr)

    def test_a_failed_rehearsal_reports_what_regressed_and_keeps_the_evidence(self):
        self.cut_signed()
        self.prove_fails("the shell terminal is gone")
        result = self.release("rehearse", "0.2.4")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("terminal_lost: the shell terminal is gone", result.stdout)
        self.assertIn("did not pass", result.stderr)
        failed = self.host / ".cache/cagents-release-rehearsal/failed-0.2.4"
        self.assertIn(f"in {failed}", result.stderr)
        self.assertEqual(sorted(path.name for path in failed.iterdir()), ["output.txt", "report.json"])

    def test_a_damaged_copy_or_download_is_refused(self):
        self.cut_signed()
        (self.root / f"bundles/0.2.4/cagents-0.2.4-{TARGET}.tar.gz").write_bytes(b"something else")
        result = self.release("rehearse", "0.2.4")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.log("prove.log"), [])

    def test_a_damaged_cached_release_is_fetched_again(self):
        self.cut_signed()
        self.assertEqual(self.release("rehearse", "0.2.4").returncode, 0)
        old = self.host / ".cache/cagents-release-rehearsal/0.2.3"
        (old / "install.sh").write_text("changed\n")
        result = self.release("rehearse", "0.2.4")
        self.assertIn("was damaged", result.stderr)
        self.assertFalse(old.exists())
        self.assertEqual(self.release("rehearse", "0.2.4").returncode, 0)

    def test_another_rehearsal_running_is_refused(self):
        self.cut_signed()
        lock = self.host / ".cache/cagents-release-rehearsal/lock"
        lock.parent.mkdir(parents=True, exist_ok=True)
        with lock.open("a") as held:
            fcntl.flock(held, fcntl.LOCK_EX)
            result = self.release("rehearse", "0.2.4")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("another rehearsal is running", result.stderr)

    def test_rehearse_needs_a_cut_and_an_older_release_published(self):
        self.assertIn("cut 0.2.4 first", self.release("rehearse", "0.2.4").stderr)
        self.cut_signed()
        for published in ("v0.2.4", "v0.3.0"):
            (self.root / "published").write_text(published + "\n")
            self.assertIn("nothing to rehearse", self.release("rehearse", "0.2.4").stderr)

    def test_a_refused_publication_leaves_no_tag_on_origin(self):
        self.cut_signed()
        (self.root / "publish-status").write_text("1")
        result = self.release("publish", "0.2.4", stdin="0.2.4\n")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("run scripts/release publish 0.2.4 again", result.stderr)
        self.assertEqual(self.git("tag", "--list", "v0.2.4", cwd=self.origin), "")
        self.assertFalse(any(line.startswith("pr create") for line in self.log("gh.log")))

    def test_a_failed_bump_opens_nothing(self):
        self.cut_signed()
        self.state("published")
        (self.root / "cargo-status").write_text("101")
        result = self.release("offer", "0.2.4")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("version bump to 0.2.5 failed", result.stderr)
        self.assertFalse(any(line.startswith("pr create") for line in self.log("gh.log")))
        self.assertFalse(any(line.startswith("land-pr") for line in self.log("calls.log")))
        self.assertEqual(self.git("branch", "--list", "release/bump-0.2.5", cwd=self.origin), "")

    def test_publish_gives_the_publisher_mains_release_summaries(self):
        self.cut_signed()
        # The summary lands on main after the cut, through another checkout.
        other = self.root / "summary-author"
        self.git("clone", "-q", "--branch", "main", str(self.origin), str(other))
        (other / "website").mkdir()
        summaries = '[{"tag": "v0.2.4", "date": "2026-11-29", "headline": "Main\'s summary.", "new": ["A."]}]\n'
        (other / "website/releases.json").write_text(summaries)
        self.git("add", ".", cwd=other)
        self.git("-c", "user.name=t", "-c", "user.email=t@example.invalid",
                 "commit", "-q", "-m", "docs(website): summarize 0.2.4", cwd=other)
        self.git("push", "-q", "origin", "main", cwd=other)
        # A refused publication removes its copy too.
        (self.root / "publish-status").write_text("1\n")
        self.assertNotEqual(self.release("publish", "0.2.4", stdin="0.2.4\n").returncode, 0)
        (self.root / "publish-status").unlink()
        result = self.release("publish", "0.2.4", stdin="0.2.4\n")
        self.assertEqual(result.returncode, 0, result.stderr)
        paths = self.log("summaries.log")
        self.assertEqual(len(paths), 2)
        self.assertFalse(any(Path(path).exists() for path in paths))
        self.assertEqual((self.root / "summaries.json").read_text(), summaries)

    def test_main_without_release_summaries_gives_the_publisher_none(self):
        self.drafted()
        # This checkout has a summary main does not; main's word counts.
        (self.repo / "website").mkdir()
        (self.repo / "website/releases.json").write_text(
            '[{"tag": "v0.2.4", "date": "2026-11-29", "headline": "Local only.", "new": ["A."]}]\n')
        self.assertEqual(self.release("rehearse", "0.2.4", "--from-draft").returncode, 0)
        result = self.release("publish", "0.2.4", "--actions", "--yes")
        self.assertEqual(result.returncode, 0, result.stderr)
        path, = self.log("summaries.log")
        self.assertEqual((self.root / "summaries.json").read_text(), "[]\n")
        self.assertFalse(Path(path).exists())

    def test_offer_resumes_past_the_offer_and_a_pull_request_already_open(self):
        digest = self.prereleased()
        (self.root / "land-statuses").write_text("1\n")
        passed = self.canaries(digest)
        result = self.release("offer", "0.2.4", "--canaries", passed, stdin="0.2.4\n")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("#77, which starts 0.2.5, did not land; run scripts/release offer 0.2.4 again", result.stderr)
        # Run again: offered already, and the bump's pull request is open.
        (self.root / "open-pr").write_text("77 chore(release): start 0.2.5 after v0.2.4\n")
        result = self.release("offer", "0.2.4")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("v0.2.4 is no nightly any more", result.stdout)
        self.assertEqual([line for line in self.log("calls.log") if line.startswith("publish-release")],
                         [f"publish-release --version 0.2.4 --dist {self.root / 'bundles/0.2.4'} --push-tag",
                          f"publish-release --version 0.2.4 --offer {digest} --canaries {passed}"])
        self.assertEqual(sum(line.startswith("pr create") for line in self.log("gh.log")), 1)
        self.assertEqual([line for line in self.log("calls.log") if line.startswith("land-pr")],
                         [self.landing(), "land-pr 77 -R CarsonBurke/cagents"])
        self.assertFalse((self.repo / ".worktrees/release-bump-0.2.5").exists())

    def landing(self):
        """How the next version's pull request lands: at the commit the script pushed, and no other."""
        return f"land-pr 77 -R CarsonBurke/cagents --expect-head {self.git('rev-parse', 'release/bump-0.2.5', cwd=self.origin)}"

    def test_a_bump_somebody_else_pushed_to_is_not_landed_by_itself(self):
        self.cut_signed()
        self.git("push", "-q", "origin", "main")
        self.state("published")
        (self.root / "land-statuses").write_text("4\n" * 4)
        refused = self.release("offer", "0.2.4")
        self.assertEqual(refused.returncode, 1)
        self.assertIn("#77, which starts 0.2.5, did not land", refused.stderr)
        self.assertEqual([line for line in self.log("calls.log") if line.startswith("land-pr")], [self.landing()] * 4)

    def test_a_bump_that_conflicts_with_main_is_made_again(self):
        self.cut_signed()
        self.git("push", "-q", "origin", "main")
        self.state("published")
        (self.root / "open-pr").write_text("77 chore(release): start 0.2.5 after v0.2.4\n")
        # GitHub shows the head from before the new push a moment longer.
        (self.root / "land-statuses").write_text("3\n4\n")
        # The open pull request's branch, from before main moved on.
        self.git("push", "-q", "origin", f"{self.feature}:refs/heads/release/bump-0.2.5")
        later = self.commit("fix(deps): a change beside the version lines")
        self.git("push", "-q", "origin", "main")
        result = self.release("offer", "0.2.4")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("conflicts with main; making the bump again", result.stdout)
        self.assertEqual([line for line in self.log("calls.log") if line.startswith("land-pr")],
                         ["land-pr 77 -R CarsonBurke/cagents"] + [self.landing()] * 2)
        self.assertEqual(self.git("rev-parse", "release/bump-0.2.5^", cwd=self.origin), later)
        self.assertFalse(any(line.startswith("pr create") for line in self.log("gh.log")))

    def test_a_tag_on_origin_that_was_never_published_says_to_publish(self):
        # Publishing pushed the signed cut's tag, then failed.
        self.bundle(self.fix)
        self.assertEqual(self.release("cut", "--commit", self.fix, "--key", str(self.root / "key")).returncode, 0)
        self.git("push", "-q", "origin", "main", "v0.2.4")
        result = self.release("cut", "--commit", self.fix)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("finish it with scripts/release publish 0.2.4", result.stderr)

    def test_commit_and_wait_together_are_refused(self):
        result = self.release("cut", "--wait", "--commit", self.fix)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("--wait releases main's tip", result.stderr)

    def test_a_failed_recut_keeps_the_earlier_cut(self):
        self.bundle(self.feature)
        dist = self.bundle(self.fix)
        self.assertEqual(self.release("cut", "--commit", self.feature).returncode, 0)
        (dist / "install.sh").write_text("#!/bin/sh\nchanged\n")
        result = self.release("cut")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.git("rev-parse", "v0.2.4^{commit}"), self.feature)
        self.assertEqual(json.loads((self.root / "bundles/0.2.4/release-metadata.json").read_text())
                         ["source_commit"], self.feature)

    def test_a_signed_cut_is_not_replaced_without_asking(self):
        self.bundle(self.feature)
        self.bundle(self.fix)
        self.assertEqual(self.release("cut", "--commit", self.feature, "--key", str(self.root / "key")).returncode, 0)
        result = self.release("cut")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("signed already", result.stdout)
        self.assertEqual(self.git("rev-parse", "v0.2.4^{commit}"), self.feature)

    def test_a_bump_drops_only_its_own_record_of_a_missing_worktree(self):
        self.cut_signed()
        self.git("push", "-q", "origin", "main")
        self.state("published")
        # An attempt that opened no pull request, whose worktree was then deleted by hand.
        leftover = self.repo / ".worktrees/release-bump-0.2.5"
        self.git("worktree", "add", "-q", "-b", "release/bump-0.2.5", str(leftover))
        shutil.rmtree(leftover)
        theirs = self.missing_worktree(self.repo)
        result = self.release("offer", "0.2.4")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('version = "0.2.5"',
                      self.git("show", "release/bump-0.2.5:Cargo.lock", cwd=self.origin))
        self.assertTrue(theirs.exists())

    def test_a_bump_attempt_that_opened_nothing_is_rebuilt(self):
        self.cut_signed()
        self.git("push", "-q", "origin", "main")
        self.state("published")
        # A leftover worktree and pushed branch from an attempt that opened no pull request.
        self.git("worktree", "add", "-q", "-b", "release/bump-0.2.5", str(self.repo / ".worktrees/release-bump-0.2.5"))
        self.git("push", "-q", "origin", "release/bump-0.2.5")
        result = self.release("offer", "0.2.4")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('version = "0.2.5"',
                      self.git("show", "release/bump-0.2.5:Cargo.lock", cwd=self.origin))

    def prereleased(self):
        """Publishes a signed cut of 0.2.4 as a prerelease; returns its metadata's digest."""
        self.bundle(self.fix)
        self.assertEqual(self.release("cut", "--key", str(self.root / "key")).returncode, 0)
        self.git("push", "-q", "origin", "main")
        result = self.release("publish", "0.2.4", stdin="0.2.4\n")
        self.assertEqual(result.returncode, 0, result.stderr)
        metadata = (self.root / "bundles/0.2.4/release-metadata.json").read_bytes()
        digest = hashlib.sha256(metadata).hexdigest()
        self.assertIn("scripts/release ship --canaries FILE", result.stdout)
        self.assertIn("scripts/release offer 0.2.4\n", result.stdout)
        self.assertEqual(json.loads(result.stdout[result.stdout.index("{\n"):result.stdout.index("\n}\n") + 2]), {
            "version": "0.2.4", "metadata_sha256": digest,
            "canaries": [{"platform": platform, "from_version": "0.2.3", "to_this": "not run", "from_this": "not run"}
                         for platform in (TARGET, "aarch64-apple-darwin")]})
        return digest

    def test_publish_leaves_main_at_the_version_until_its_canaries_passed(self):
        digest = self.prereleased()
        self.assertEqual(self.git("rev-parse", "v0.2.4^{commit}", cwd=self.origin), self.fix)
        self.assertIn(f"publish-release --version 0.2.4 --dist {self.root / 'bundles/0.2.4'} --push-tag",
                      self.log("calls.log"))
        # Again it says what is left to do, and publishes nothing twice.
        again = self.release("publish", "0.2.4")
        self.assertEqual(again.returncode, 0, again.stderr)
        self.assertIn("published already", again.stdout)
        self.assertIn(digest, again.stdout)
        self.assertEqual(sum(line.startswith("publish-release") for line in self.log("calls.log")), 1)
        self.assertIn("published already; there is no draft to rehearse",
                      self.release("rehearse", "0.2.4", "--from-draft").stderr)
        self.assertFalse(any(line.startswith("pr ") for line in self.log("gh.log")))
        self.assertFalse(any(line.startswith("land-pr") for line in self.log("calls.log")))

    def test_only_a_prerelease_with_canary_results_is_offered(self):
        for state in (None, "draft"):
            if state:
                self.state(state)
            self.assertIn("v0.2.4 is not published yet",
                          self.release("offer", "0.2.4", "--canaries", "passed.json", "--yes").stderr)
        (self.root / "release-state").unlink()
        digest = self.prereleased()
        # Without a workflow for the canaries, they are run by hand.
        by_hand = self.release("offer", "0.2.4", "--yes")
        self.assertEqual(by_hand.returncode, 1)
        self.assertIn('"to_this": "not run"', by_hand.stdout)
        self.assertIn("there is no passed.json",
                      self.release("offer", "0.2.4", "--canaries", "passed.json", "--yes").stderr)
        failed = self.release("offer", "0.2.4", "--canaries", self.canaries(digest, mac="failed"), "--yes")
        self.assertIn("v0.2.4 is not offered to everybody: a canary could not update to it", failed.stderr)
        passed = self.canaries(digest)
        self.assertIn("not offered", self.release("offer", "0.2.4", "--canaries", passed, stdin="0.2.3\n").stderr)
        (self.root / "published").write_text("v0.2.10\n")
        self.assertIn("everybody was offered v0.2.10 already, which is newer than v0.2.4",
                      self.release("offer", "0.2.4", "--canaries", passed, "--yes").stderr)
        (self.root / "published").unlink()
        (self.root / "release-body").write_text("Notes\n<!-- offered to everybody -->\n")
        self.assertIn("v0.2.4 was taken back, which is for good",
                      self.release("offer", "0.2.4", "--canaries", passed, "--yes").stderr)
        (self.root / "release-body").unlink()
        (self.root / "publish-status").write_text("1")
        refused = self.release("offer", "0.2.4", "--canaries", passed, "--yes")
        self.assertIn("v0.2.4 is not offered to everybody", refused.stderr)
        # Offered once and then withdrawn: the release before it is the latest.
        (self.root / "publish-status").unlink()
        self.state("published")
        (self.root / "published").write_text("v0.2.3\n")
        self.assertIn("the latest release is v0.2.3, not v0.2.4", self.release("offer", "0.2.4").stderr)
        self.assertFalse(any(line.startswith("pr ") for line in self.log("gh.log")))
        self.assertEqual(sum("--offer" in line for line in self.log("calls.log")), 1)

    def test_offer_makes_it_the_latest_then_lands_the_next_versions_bump(self):
        digest = self.prereleased()
        passed = self.canaries(digest)
        result = self.release("offer", "0.2.4", "--canaries", passed, stdin="0.2.4\n")
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = self.log("calls.log")
        self.assertLess(calls.index(f"publish-release --version 0.2.4 --offer {digest} --canaries {passed}"),
                        calls.index(self.landing()))
        create = next(line for line in self.log("gh.log") if line.startswith("pr create"))
        self.assertIn("--head release/bump-0.2.5", create)
        self.assertIn("--title chore(release): start 0.2.5 after v0.2.4", create)
        branch = self.git("show", "release/bump-0.2.5:crates/ceditor/Cargo.toml", cwd=self.origin)
        self.assertIn('version = "0.2.5"', branch)
        lock = self.git("show", "release/bump-0.2.5:Cargo.lock", cwd=self.origin)
        self.assertIn('name = "cagents-cli"\nversion = "0.2.5"', lock)
        self.assertEqual(lock.count('version = "0.2.5"'), 7)
        self.assertEqual(self.git("log", "-1", "--format=%s", "release/bump-0.2.5", cwd=self.origin),
                         "chore(release): start 0.2.5 after v0.2.4")
        self.assertFalse((self.repo / ".worktrees/release-bump-0.2.5").exists())

    def test_a_nightly_is_offered_long_after_main_has_moved_on(self):
        sha, digest = self.shippable()
        self.canaries(digest, 501)
        shipped = self.release("ship", "--yes")
        self.assertEqual(shipped.returncode, 0, shipped.stderr)
        # The next version landed, and another nightly has been offered since the canaries ran.
        self.git("push", "-q", "origin", "refs/remotes/origin/release/bump-0.2.5:refs/heads/main")
        self.git("fetch", "-q", "origin")
        self.git("checkout", "-q", "--detach", "origin/main")
        (self.root / "published").write_text("v0.2.3\n")
        self.canaries(digest, 501, source="0.2.2")
        self.canaries(digest, 502)
        # It was shipped from another computer, so its tag is not here.
        self.git("tag", "-d", "v0.2.4")
        result = self.release("offer", "0.2.4", stdin="0.2.4\n")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertRegex(self.publications()[-1],
                         f"publish-release --version 0.2.4 --offer {digest} --canaries /.*/502-1/canaries.json")
        self.assertIn("Not shown: that v0.2.4 updates on to a next version on both platforms.", result.stdout)
        self.assertIn("needs no version bump", result.stdout)
        self.assertEqual(self.git("rev-parse", "v0.2.4^{commit}"), sha)

    def test_canaries_that_github_no_longer_has_run_again_for_an_offer(self):
        _, digest = self.shippable()
        self.canaries(digest, 501)
        self.assertEqual(self.release("ship", "--yes").returncode, 0)
        (self.root / "canaries-501.json").unlink()
        self.canaries(digest, 502, mac="failed")
        failed = self.release("offer", "0.2.4", "--yes")
        self.assertIn("v0.2.4 is not offered to everybody: a canary could not update to it", failed.stderr)
        self.assertIn("gh workflow run release-canary.yml -R CarsonBurke/cagents --ref main -f version=0.2.4", failed.stderr)
        self.canaries(digest, 502)
        result = self.release("offer", "0.2.4", "--yes")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_a_nightly_main_has_gone_on_from_needs_no_giving_up(self):
        self.prereleased()
        self.set_version("0.2.5")
        self.commit("chore(release): start 0.2.5 after v0.2.4")
        self.git("push", "-q", "origin", "main")
        refused = self.release("abandon", "0.2.4", "--reason", "It is no good.")
        self.assertIn("there is nothing to give up; to stop offering it to those who get nightlies: scripts/release withhold 0.2.4", refused.stderr)
        self.assertNotIn("Type 0.2.4", refused.stdout)

    def test_canaries_update_from_the_newest_offered_release_even_if_an_older_one_is_the_latest(self):
        _, digest = self.shippable()
        self.github_releases(("0.2.1", "offered"), ("0.2.2", "taken back"), ("0.2.3", "offered"), latest="0.2.1")
        # A failure from another version says nothing about this one.
        self.canaries(digest, 501, linux="failed", source="0.2.1")
        self.canaries(digest, 502)
        result = self.release("ship", "--yes")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("machine updated from 0.2.3 to v0.2.4", result.stdout)

    def test_a_version_main_gave_up_is_not_offered(self):
        self.prereleased()
        script = self.repo / "scripts/release-metadata"
        script.write_text(script.read_text().replace("ABANDONED_TAGS = frozenset({\n", 'ABANDONED_TAGS = frozenset({\n    "v0.2.4",\n'))
        self.commit("chore(release): start 0.2.5, abandoning v0.2.4")
        self.git("push", "-q", "origin", "main")
        self.assertIn("main gave v0.2.4 up", self.release("offer", "0.2.4", "--yes").stderr)

    def github_releases(self, *releases, latest):
        """The releases on GitHub: each a version and whether it is a nightly, offered or taken back."""
        marker = "\n<!-- offered to everybody -->\n"
        (self.root / "releases.json").write_text(json.dumps([
            {"id": number, "tag_name": f"v{version}", "name": f"cagents and ceditor v{version}", "draft": False,
             "prerelease": kind != "offered", "latest": version == latest, "body": "Notes" + (marker if kind != "nightly" else "")}
            for number, (version, kind) in enumerate(releases, 1)]))

    def named_nightly(self):
        """The version those who get nightlies are offered."""
        named = self.root / "nightly/cagents-nightly.json"
        return json.loads(named.read_text())["version"] if named.exists() else None

    def name_nightly(self, version):
        (self.root / "nightly").mkdir(exist_ok=True)
        (self.root / "nightly/cagents-nightly.json").write_text(json.dumps({"version": version}))

    def test_ship_offers_a_nightly_to_those_who_get_them_once_its_canaries_passed(self):
        _, digest = self.shippable()
        self.canaries(digest, 501)
        (self.root / "nightly-fails-upload").touch()
        failed = self.release("ship", "--yes")
        self.assertIn("v0.2.4 may not be offered to those who get nightlies yet; run scripts/release ship again", failed.stderr)
        self.assertIsNone(self.named_nightly())
        self.assertFalse(any(line.startswith("pr create") for line in self.log("gh.log")))
        # It goes on from there, with the release that names it made already.
        (self.root / "nightly-fails-upload").unlink()
        result = self.release("ship", "--yes")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Those who get nightlies are offered v0.2.4.\n", result.stdout)
        self.assertEqual(self.named_nightly(), "0.2.4")
        asked = self.log("gh.log")
        self.assertEqual(sum(line.startswith("release create nightly") for line in asked), 1)
        self.assertLess(max(idx for idx, line in enumerate(asked) if line.startswith("release upload nightly")),
                        next(idx for idx, line in enumerate(asked) if line.startswith("pr create")))

    def test_ship_names_the_nightly_where_the_app_looks_for_it(self):
        ship = (ROOT / "scripts/release-ship.sh").read_text()
        tag, name = (re.search(rf"^NIGHTLY_{part}=(.+)$", ship, re.MULTILINE)[1] for part in ("RELEASE", "FILE"))
        for feed in ("crates/cagents-stage/src/feed.rs", "src/update/feed.rs"):
            self.assertIn(f'"download/{tag}/{name}"', (ROOT / feed).read_text())

    def test_ship_never_goes_back_to_an_older_nightly(self):
        _, digest = self.shippable()
        self.name_nightly("0.2.10")
        self.canaries(digest, 501)
        result = self.release("ship", "--yes")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("are offered v0.2.10 already", result.stdout)
        self.assertEqual(self.named_nightly(), "0.2.10")

    def test_failed_canaries_leave_the_nightly_before_on_offer(self):
        _, digest = self.shippable()
        self.name_nightly("0.2.3")
        self.canaries(digest, 501, linux="failed")
        self.assertIn("a canary could not update to it", self.release("ship", "--yes").stderr)
        self.assertEqual(self.named_nightly(), "0.2.3")

    def test_a_withheld_nightly_gives_way_to_what_everybody_is_offered(self):
        self.prereleased()
        self.name_nightly("0.2.4")
        (self.root / "nightly-fails-download").touch()
        self.assertIn("v0.2.4 may still be offered", self.release("withhold", "0.2.4").stderr)
        (self.root / "nightly-fails-download").unlink()
        self.assertEqual(self.named_nightly(), "0.2.4")
        result = self.release("withhold", "0.2.4")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("are not offered v0.2.4", result.stdout)
        self.assertEqual(self.named_nightly(), "0.2.3")
        # Again it changes nothing, but it goes on where a replacement was cut off.
        uploads = lambda: sum(line.startswith("release upload nightly") for line in self.log("gh.log"))
        self.assertEqual((self.release("withhold", "0.2.4").returncode, uploads()), (0, 1))
        (self.root / "nightly-broken").touch()
        self.assertEqual((self.release("withhold", "0.2.4").returncode, uploads()), (0, 2))
        self.assertEqual(json.loads((self.root / "nightly/cagents-nightly.json").read_text()),
                         {"version": "0.2.3", "withheld": "0.2.4"})
        # An older one that is withheld later leaves the newer one withheld.
        self.assertEqual(self.release("withhold", "0.2.4").returncode, 0)
        (self.root / "nightly/cagents-nightly.json").write_text('{"version": "0.2.3", "withheld": "0.2.6"}')
        self.assertEqual(self.release("withhold", "0.2.4").returncode, 0)
        self.assertEqual(json.loads((self.root / "nightly/cagents-nightly.json").read_text()),
                         {"version": "0.2.3", "withheld": "0.2.6"})
        # A newer one is none of its business, unless it leads an older generation here.
        self.name_nightly("0.2.5")
        self.leads("0.2.5", generation_1="0.2.4", generation_2="0.2.5")
        still = self.release("withhold", "0.2.4")
        self.assertEqual(still.returncode, 1)
        self.assertIn("v0.2.5, which those who get nightlies are offered, still leads builds of an older trust generation to "
                      "v0.2.4. To stop that too: scripts/release withhold 0.2.5", still.stderr)
        self.assertNotIn("not offered v0.2.4", still.stdout)
        (self.root / "downloads-fail").touch()
        unknown = self.release("withhold", "0.2.4")
        self.assertEqual((unknown.returncode, unknown.stdout), (1, ""))
        self.assertIn("cannot download the metadata of v0.2.5", unknown.stderr)
        self.assertIn("not offered v0.2.4 itself any more, but v0.2.5, which may still lead builds of an older trust generation "
                      "to it", unknown.stderr)
        (self.root / "downloads-fail").unlink()
        self.leads("0.2.5", generation_1="0.2.3", generation_2="0.2.5")
        self.assertEqual(self.release("withhold", "0.2.4").returncode, 0)
        # Computers can still have it ready, so the app has to know.
        self.assertEqual(json.loads((self.root / "nightly/cagents-nightly.json").read_text()),
                         {"version": "0.2.5", "withheld": "0.2.4"})
        before = uploads()
        self.assertEqual((self.release("withhold", "0.2.4").returncode, uploads()), (0, before))

    def test_a_nightly_stays_withheld_when_a_newer_one_is_offered(self):
        _, digest = self.shippable()
        self.canaries(digest, 501)
        (self.root / "nightly").mkdir()
        named = self.root / "nightly/cagents-nightly.json"
        named.write_text('{"version": "0.2.2", "withheld": "0.2.3"}')
        result = self.release("ship", "--yes")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Those who get nightlies are offered v0.2.4.\n", result.stdout)
        self.assertEqual(json.loads(named.read_text()), {"version": "0.2.4", "withheld": "0.2.3"})

    def test_ship_does_not_offer_a_withheld_nightly_again_but_nightly_does(self):
        _, digest = self.shippable()
        self.canaries(digest, 501)
        # Withheld on another computer while this one waits for the canaries, and cut
        # off there just before the new file got its name.
        (self.root / "nightly").mkdir()
        (self.root / "nightly/cagents-nightly.uploading.json").write_text('{"version": "0.2.3", "withheld": "0.2.4"}')
        result = self.release("ship", "--yes")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("as it was withheld", result.stdout)
        self.assertNotIn("scripts/release offer", result.stdout)
        self.assertEqual(self.named_nightly(), "0.2.3")
        self.github_releases(("0.2.30", "nightly"), ("0.2.29", "offered"), latest="0.2.29")
        self.assertEqual(self.release("nightly", "0.2.30").returncode, 0)
        self.assertEqual(self.named_nightly(), "0.2.3")
        self.assertEqual(self.release("withhold", "0.2.30").returncode, 0)
        # Not while it leads an older generation to one that was taken back.
        self.github_releases(("0.2.30", "nightly"), ("0.2.28", "taken back"), ("0.2.29", "offered"), latest="0.2.29")
        self.leads("0.2.30", generation_1="0.2.28", generation_2="0.2.30")
        refused = self.release("nightly", "0.2.30").stderr
        self.assertIn("v0.2.30 would offer v0.2.28, which is not offered to everybody now", refused)
        self.assertIn("so it stays withheld", refused)
        self.assertEqual(self.named_nightly(), "0.2.3")
        self.leads("0.2.30", generation_1="0.2.29", generation_2="0.2.30")
        result = self.release("nightly", "0.2.30")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads((self.root / "nightly/cagents-nightly.json").read_text()), {"version": "0.2.30"})

    def test_nightly_offers_a_withheld_nightly_the_file_names_already(self):
        self.git("push", "-q", "origin", "main")
        self.github_releases(("0.2.29", "offered"), ("0.2.30", "nightly"), latest="0.2.29")
        self.leads("0.2.30", generation_1="0.2.29", generation_2="0.2.30")
        (self.root / "nightly").mkdir()
        named = self.root / "nightly/cagents-nightly.json"
        named.write_text('{"version": "0.2.30", "withheld": "0.2.30"}')
        result = self.release("nightly", "0.2.30")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Those who get nightlies are offered v0.2.30.\n", result.stdout)
        self.assertEqual(json.loads(named.read_text()), {"version": "0.2.30"})

    def test_a_nightly_file_cut_off_while_it_is_replaced_forgets_nothing(self):
        self.git("push", "-q", "origin", "main")
        self.github_releases(("0.2.29", "offered"), ("0.2.30", "nightly"), ("0.2.31", "nightly"), latest="0.2.29")
        folder = self.root / "nightly"
        folder.mkdir()
        named, uploading = folder / "cagents-nightly.json", folder / "cagents-nightly.uploading.json"
        old, new = {"version": "0.2.29", "withheld": "0.2.30"}, {"version": "0.2.29", "withheld": "0.2.31"}
        for step in ("upload", "DELETE", "PATCH"):
            for when in ("fails", "cut"):
                with self.subTest(step=step, when=when):
                    uploading.unlink(missing_ok=True)
                    named.write_text(json.dumps(old))
                    cut = self.root / f"nightly-{when}-{step}"
                    cut.touch()
                    self.assertIn("v0.2.31 may still be offered", self.release("withhold", "0.2.31").stderr)
                    cut.unlink()
                    # Either the old one still counts, or all of the new one is there.
                    if named.exists():
                        self.assertIn(json.loads(named.read_text()), (old, new))
                    else:
                        self.assertEqual(json.loads(uploading.read_text()), new)
                    result = self.release("withhold", "0.2.31")
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual({path.name: json.loads(path.read_text()) for path in folder.iterdir()}, {named.name: new})

    def test_nightly_says_what_those_who_get_nightlies_are_offered_instead(self):
        self.git("push", "-q", "origin", "main")
        self.github_releases(("0.2.28", "nightly"), ("0.2.29", "offered"), ("0.2.30", "nightly"), ("0.2.31", "nightly"),
                             latest="0.2.29")
        for version, named, said in (("0.2.30", "0.2.31", "are offered v0.2.31, not v0.2.30"),
                                     # They get the stable release where that is newer.
                                     ("0.2.30", "0.2.28", "are offered v0.2.29, not v0.2.30"),
                                     ("0.2.28", "0.2.28", "are offered v0.2.29, not v0.2.28"),
                                     ("0.2.30", None, "are offered v0.2.29, not v0.2.30"),
                                     ("0.2.30", "0.2.30", None)):
            with self.subTest(version=version, named=named):
                shutil.rmtree(self.root / "nightly", ignore_errors=True)
                if named:
                    self.name_nightly(named)
                result = self.release("nightly", version)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn(f"v{version} is a nightly already.", result.stdout)
                if said:
                    self.assertIn(f"Those who get nightlies {said}.\n", result.stdout)
                else:
                    self.assertNotIn("Those who get nightlies", result.stdout)
                self.assertEqual(self.named_nightly(), named)

    def test_ship_offers_nobody_a_release_that_was_taken_back(self):
        _, digest = self.shippable()
        self.canaries(digest, 501)
        (self.root / "release-body").write_text("Notes\n<!-- offered to everybody -->\n")
        result = self.release("ship", "--yes")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("v0.2.4 was taken back, so nobody is offered it", result.stdout)
        self.assertNotIn("scripts/release offer", result.stdout)
        self.assertIsNone(self.named_nightly())

    def test_ship_withholds_a_nightly_that_leads_older_builds_to_a_release_taken_back(self):
        self.shippable()
        self.github_releases(("0.2.2", "offered"), ("0.2.3", "offered"), latest="0.2.3")
        self.leads("0.2.4", generation_1="0.2.3", generation_2="0.2.4")
        digest = hashlib.sha256((self.root / "drafts/v0.2.4/release-metadata-2.json").read_bytes()).hexdigest()
        # Its canaries do not finish, and v0.2.3 is taken back before they run again.
        self.assertIn("did not finish", self.release("ship", "--yes").stderr)
        self.github_releases(("0.2.2", "offered"), ("0.2.3", "taken back"), ("0.2.4", "nightly"), latest="0.2.2")
        self.assertEqual(self.release("withhold", "0.2.3").returncode, 0)
        run_id = json.loads((self.root / "canary-runs").read_text())[0]["databaseId"] + 1
        self.canaries(digest, run_id, source="0.2.2")
        named = self.root / "nightly/cagents-nightly.json"
        # Not knowing where it leads, it offers nothing and starts nothing.
        (self.root / "downloads-fail").touch()
        failed = self.release("ship", "--yes")
        self.assertIn("cannot download the metadata of v0.2.4", failed.stderr)
        self.assertIn("v0.2.4 may not be offered to those who get nightlies yet; run scripts/release ship again", failed.stderr)
        self.assertEqual(json.loads(named.read_text()), {"version": "0.2.2", "withheld": "0.2.3"})
        self.assertFalse(any(line.startswith("pr create") for line in self.log("gh.log")))
        (self.root / "downloads-fail").unlink()
        # A ship from before can have offered it already, and main still goes on.
        for before in ({"version": "0.2.2", "withheld": "0.2.3"}, {"version": "0.2.4"}):
            with self.subTest(before=before):
                named.write_text(json.dumps(before))
                result = self.release("ship", "--yes")
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("Those who get nightlies are not offered v0.2.4. Computers that have it keep it.\nIt leads builds of "
                              "an older trust generation to v0.2.3, which is not offered to everybody now.\n", result.stdout)
                self.assertNotIn("are offered v0.2.4", result.stdout)
                self.assertNotIn("scripts/release offer", result.stdout)
                self.assertEqual(json.loads(named.read_text()), {"version": "0.2.2", "withheld": "0.2.4"})
        self.assertTrue(any(line.startswith("pr create") for line in self.log("gh.log")))

    def test_a_version_given_up_is_not_offered_to_those_who_get_nightlies(self):
        self.prereleased()
        self.name_nightly("0.2.4")
        result = self.release("abandon", "0.2.4", "--reason", "It hangs.", "--yes")
        self.assertIn("are not offered v0.2.4", result.stdout)
        self.assertEqual(self.named_nightly(), "0.2.3")

    def test_what_everybody_is_offered_is_not_withheld(self):
        self.prereleased()
        self.state("published")
        (self.root / "published").write_text("v0.2.4\n")
        self.name_nightly("0.2.4")
        self.assertIn("everybody is offered v0.2.4", self.release("withhold", "0.2.4").stderr)
        self.assertEqual(self.named_nightly(), "0.2.4")
        # Nor while the file names an older one, for they are offered the newer of the two.
        self.name_nightly("0.2.3")
        self.assertIn("everybody is offered v0.2.4", self.release("withhold", "0.2.4").stderr)
        self.assertEqual(json.loads((self.root / "nightly/cagents-nightly.json").read_text()), {"version": "0.2.3"})
        # A newer nightly is what they get instead, whatever everybody is offered.
        self.name_nightly("0.2.5")
        self.leads("0.2.5", generation_2="0.2.5")
        self.assertEqual(self.release("withhold", "0.2.4").returncode, 0)
        self.assertEqual(self.named_nightly(), "0.2.5")

    def leads(self, version, **generations):
        """The metadata of VERSION on GitHub: the release that each generation's names."""
        draft = self.root / f"drafts/v{version}"
        draft.mkdir(parents=True, exist_ok=True)
        for generation, named in generations.items():
            number = generation.removeprefix("generation_")
            name = "release-metadata.json" if number == "1" else f"release-metadata-{number}.json"
            (draft / name).write_text(json.dumps({"version": named}) + "\n")

    def github_release(self, version):
        releases = json.loads((self.root / "releases.json").read_text())
        return next(release for release in releases if release["tag_name"] == f"v{version}")

    def test_the_newest_offered_release_becomes_a_nightly_again(self):
        self.git("push", "-q", "origin", "main")
        self.github_releases(("0.2.31", "nightly"), ("0.2.30", "offered"), ("0.2.28", "taken back"), ("0.2.29", "offered"),
                             ("0.2.26", "offered"), latest="0.2.26")
        self.assertIn("the latest release is v0.2.26, not v0.2.30", self.release("nightly", "0.2.30", "--yes").stderr)
        self.github_releases(("0.2.31", "nightly"), ("0.2.30", "offered"), ("0.2.28", "taken back"), ("0.2.29", "offered"),
                             latest="0.2.30")
        self.leads("0.2.29", generation_1="0.2.29", generation_2="0.2.29")
        self.leads("0.2.30", generation_1="0.2.29", generation_2="0.2.30")
        refused = self.release("nightly", "0.2.30", stdin="0.2.29\n")
        self.assertIn("Everybody is offered v0.2.29 again instead of v0.2.30. Computers that have v0.2.30 keep it.", refused.stdout)
        self.assertIn("nothing changed", refused.stderr)
        for version, reason in {"0.2.29": "only the newest", "0.2.28": "was taken back", "0.2.27": "is not published",
                                "0.2.19": "it could never be offered again"}.items():
            self.assertIn(reason, self.release("nightly", version, "--yes").stderr)
        # Cut off between the two changes, it goes on when run again.
        (self.root / "patch-2-fails").touch()
        self.assertIn("v0.2.29 is the latest release, but v0.2.30 is no nightly yet",
                      self.release("nightly", "0.2.30", "--yes").stderr)
        (self.root / "patch-2-fails").unlink()
        self.assertFalse(any(line.startswith("workflow run pages.yml") for line in self.log("gh.log")))
        result = self.release("nightly", "0.2.30", stdin="0.2.30\n")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Everybody is offered v0.2.29 already. Computers that have v0.2.30 keep it.", result.stdout)
        self.assertTrue(self.github_release("0.2.29")["latest"])
        self.assertEqual(self.named_nightly(), "0.2.30")
        nightly = self.github_release("0.2.30")
        self.assertEqual((nightly["prerelease"], nightly["latest"], nightly["name"], nightly["body"].strip()),
                         (True, False, "cagents and ceditor v0.2.30 (nightly)", "Notes"))
        self.assertIn("workflow run pages.yml -R CarsonBurke/cagents --ref main", self.log("gh.log"))
        # Again, it only builds the site again; and the one left has none before it.
        self.assertIn("is a nightly already", self.release("nightly", "0.2.30").stdout)
        self.assertIn("no release before v0.2.29", self.release("nightly", "0.2.29", "--yes").stderr)

    def nightly_refusal(self, **generations):
        """Why v0.2.23 can't become a nightly while v0.2.21 leads GENERATIONS there."""
        self.leads("0.2.21", **generations)
        refused = self.release("nightly", "0.2.23", "--yes")
        self.assertEqual(refused.returncode, 1)
        return refused.stderr

    def test_a_nightly_leaves_no_generation_led_to_a_release_that_is_not_offered(self):
        self.git("push", "-q", "origin", "main")
        # v0.2.20 began generation 3 and was taken back, and v0.2.23 is the repair.
        self.github_releases(("0.2.4", "offered"), ("0.2.20", "taken back"), ("0.2.21", "offered"), ("0.2.22", "nightly"),
                             ("0.2.23", "offered"), latest="0.2.23")
        self.leads("0.2.23", generation_2="0.2.23", generation_3="0.2.23")
        self.name_nightly("0.2.22")
        before = (self.root / "releases.json").read_text()
        for named, reason in (("0.2.20", "v0.2.21 would offer v0.2.20, which is not offered to everybody now, to builds of an "
                                         "older trust generation (release-metadata-2.json)"),
                              ("0.2.22", "v0.2.21 would offer v0.2.22,"),
                              ("", "cannot read which release v0.2.21 offers in release-metadata-2.json")):
            with self.subTest(named=named):
                self.assertIn(reason, self.nightly_refusal(generation_1="0.2.4", generation_2=named, generation_3="0.2.21"))
                self.assertEqual((self.root / "releases.json").read_text(), before)
                self.assertFalse(any(line.startswith("workflow run pages.yml") for line in self.log("gh.log")))
        self.assertIn("don't make v0.2.21 the latest instead", self.nightly_refusal(generation_2="0.2.20"))
        # Where it is the latest already, those builds are led there now.
        offered = json.loads(before)
        for release in offered:
            release["latest"] = release["tag_name"] == "v0.2.21"
        (self.root / "releases.json").write_text(json.dumps(offered))
        refused = self.nightly_refusal(generation_2="0.2.20")
        self.assertIn("v0.2.21 is the latest release already, so older installs are being offered that now", refused)
        self.assertNotIn("don't make v0.2.21 the latest", refused)
        (self.root / "releases.json").write_text(before)
        # Without its metadata, nothing says where it leads.
        (self.root / "downloads-fail").touch()
        self.assertIn("cannot download the metadata of v0.2.21; run the same command again", self.nightly_refusal())
        (self.root / "downloads-fail").unlink()
        # Nor can the new nightly lead there itself.
        self.leads("0.2.23", generation_2="0.2.20")
        refused = self.nightly_refusal(generation_2="0.2.4")
        self.assertIn("v0.2.23 would offer v0.2.20,", refused)
        self.assertIn("so it can't be a nightly, nor be offered again", refused)
        self.assertEqual((self.root / "releases.json").read_text(), before)
        self.assertEqual(self.named_nightly(), "0.2.22")
        # Each names one that is offered.
        self.leads("0.2.23", generation_2="0.2.23")
        result = self.release("nightly", "0.2.23", "--yes")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(self.github_release("0.2.21")["latest"])
        self.assertEqual(self.named_nightly(), "0.2.23")

    def test_a_release_made_a_nightly_again_is_offered_again(self):
        self.set_version("0.2.31")
        self.commit("chore(release): start 0.2.31 after v0.2.30")
        self.git("tag", "-a", "v0.2.30", "-m", "v0.2.30", self.fix)
        self.git("push", "-q", "origin", "main", "v0.2.30")
        self.github_releases(("0.2.29", "offered"), ("0.2.30", "offered"), latest="0.2.30")
        self.leads("0.2.29", generation_2="0.2.29")
        self.leads("0.2.30", generation_2="0.2.30")
        self.assertEqual(self.release("nightly", "0.2.30", "--yes").returncode, 0)
        self.assertTrue(self.github_release("0.2.30")["prerelease"])
        digest = hashlib.sha256((self.root / "drafts/v0.2.30/release-metadata-2.json").read_bytes()).hexdigest()
        canaries = self.root / "canaries.json"
        canaries.write_text(json.dumps({"version": "0.2.30", "metadata_sha256": digest, "canaries": [
            {"platform": platform, "from_version": "0.2.29", "to_this": "passed", "from_this": "passed"}
            for platform in (TARGET, "aarch64-apple-darwin")]}))
        result = self.release("offer", "0.2.30", "--canaries", str(canaries), "--yes")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.publications(), [f"publish-release --version 0.2.30 --offer {digest} --canaries {canaries}"])
        offered = self.github_release("0.2.30")
        self.assertEqual((offered["prerelease"], offered["latest"]), (False, True))

    def test_a_nightly_older_than_one_still_offered_is_refused_before_its_canaries(self):
        _, digest = self.shippable()
        self.canaries(digest, 501)
        self.assertEqual(self.release("ship", "--yes").returncode, 0)
        # Everybody went from v0.2.6, which was taken back, to v0.2.3, though v0.2.5 is still offered.
        self.github_releases(("0.2.3", "offered"), ("0.2.4", "nightly"), ("0.2.5", "offered"), ("0.2.6", "taken back"), latest="0.2.3")
        (self.root / "canaries-501.json").unlink()
        asked = len(self.log("gh.log"))
        refused = self.release("offer", "0.2.4", "--yes")
        self.assertIn("everybody was offered v0.2.5 already, which is newer than v0.2.4", refused.stderr)
        self.assertFalse(any(line.startswith("workflow run") for line in self.log("gh.log")[asked:]))

    def test_the_canary_steps_name_the_newest_release_still_offered(self):
        self.github_releases(("0.2.1", "offered"), ("0.2.2", "taken back"), ("0.2.3", "offered"), latest="0.2.1")
        self.prereleased()  # Its steps say 0.2.3.

    def test_canaries_that_do_not_say_whether_they_updated_on_are_not_finished(self):
        digest = self.prereleased()
        path = Path(self.canaries(digest))
        document = json.loads(path.read_text())
        del document["canaries"][0]["from_this"]
        path.write_text(json.dumps(document))
        refused = self.release("offer", "0.2.4", "--canaries", str(path), "--yes")
        self.assertIn("does not say that both canaries updated from 0.2.3 to v0.2.4", refused.stderr)
        self.assertEqual(sum("--offer" in line for line in self.log("calls.log")), 0)

    def test_offer_needs_no_bump_once_main_has_moved_on(self):
        self.bundle(self.fix)
        self.assertEqual(self.release("cut", "--key", str(self.root / "key")).returncode, 0)
        self.set_version("0.2.4")
        for path in self.repo.rglob("Cargo.toml"):
            path.write_text(path.read_text().replace('version = "0.2.4"', 'version = "0.3.0"'))
        self.commit("chore(release): start 0.3.0")
        self.git("push", "-q", "origin", "main")
        self.state("published")
        result = self.release("offer", "0.2.4")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("needs no version bump", result.stdout)
        self.assertFalse(any(line.startswith("pr ") for line in self.log("gh.log")))

    def test_cut_with_a_mac_carries_the_macos_release_built_from_the_commit(self):
        # A commit from before the macOS packaging cannot build it.
        self.bundle(self.fix)
        result = self.release("cut", "--commit", self.fix, "--macos-host", "mac")
        self.assertIn("has no scripts/package-macos", result.stderr)
        self.assertFalse((self.root / "bundles/0.2.4").exists())
        self.tool(self.repo / "scripts/package-macos", PACKAGE_MACOS)
        macos = self.commit("feat(release): build the macOS release")
        self.git("push", "-q", "origin", "main")
        self.bundle(macos)
        result = self.release("cut", "--commit", macos, "--macos-host", "mac")
        self.assertEqual(result.returncode, 0, result.stderr)
        bundle = self.root / "bundles/0.2.4"
        archive = "cagents-0.2.4-aarch64-apple-darwin.tar.gz"
        self.assertEqual((bundle / archive).read_text(), "macOS archive 0.2.4\n")
        metadata = json.loads((bundle / "release-metadata.json").read_text())
        self.assertEqual(metadata["targets"][1]["products"]["cagents"]["archive"], archive)
        self.assertIn("SHA256SUMS-macos", metadata["assets"])
        epoch = self.git("show", "-s", "--format=%ct", macos)
        target = self.host / "Library/Caches/cagents-release/target"
        self.assertIn(f"package-macos 0.2.4 epoch={epoch} target={target} git=no", self.log("calls.log"))
        # Only the build lock and the Cargo target stay on the Mac.
        self.assertTrue((self.host / "Library/Caches/cagents-release/.build.lock").is_file())
        self.assertEqual([path.name for path in (self.host / "Library/Caches/cagents-release").iterdir()
                          if path.name not in ("target", ".build.lock")], [])
        # Bytes that do not match their checksums are refused, and leave the earlier cut.
        (self.root / "macos-damaged").touch()
        result = self.release("cut", "--commit", macos, "--macos-host", "mac", stdin="y\n")
        self.assertIn("does not match its checksums", result.stderr)
        self.assertEqual(json.loads((bundle / "release-metadata.json").read_text()), metadata)
        # Actions uses its own macOS runner.
        refused = self.release("cut", "--actions", "--macos-host", "mac")
        self.assertIn("GitHub Actions builds macOS on its runner", refused.stderr)

    def test_dry_run_checks_both_platforms_without_touching_tags_or_an_existing_cut(self):
        self.tool(self.repo / "scripts/package-macos", PACKAGE_MACOS)
        macos = self.commit("feat(release): build the macOS release")
        self.git("push", "-q", "origin", "main")
        for tag in ("remote-only", "update-status"):
            self.git("update-ref", f"refs/tags/{tag}", macos, cwd=self.origin)
        self.bundle(macos)
        bundle = self.root / "bundles/0.2.4"
        bundle.mkdir(parents=True)
        signature = bundle / "release-metadata.json.sig"
        signature.write_text("existing signature")
        tags = self.git("show-ref", "--tags")
        remote_tags = self.git("show-ref", "--tags", cwd=self.origin)
        self.env["CAGENTS_RELEASE_SIGNING_KEY"] = "fixture-key"
        args = ("cut", "--commit", macos, "--macos-host", "mac", "--dry-run")

        result = self.release(*args)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"Dry run verified v0.2.4 from {macos}", result.stdout)
        self.assertTrue(any(line.startswith("package-macos ") for line in self.log("calls.log")))
        (self.root / "macos-damaged").touch()
        result = self.release(*args)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("does not match its checksums", result.stderr)
        self.assertEqual(self.git("show-ref", "--tags"), tags)
        self.assertEqual(self.git("show-ref", "--tags", cwd=self.origin), remote_tags)
        self.assertEqual(signature.read_text(), "existing signature")
        self.assertEqual(list(bundle.parent.glob(".dry-run-*")), [])
        self.assertFalse(any(line.startswith(("sign ", "publish ")) for line in self.log("calls.log")))

    def test_dry_and_normal_cuts_use_the_remote_maintenance_release(self):
        # The previous release branched off after the feature. Its annotated
        # tag and commit are available only on origin.
        self.git("tag", "-a", "v0.2.2", "-m", "earlier release", self.base)
        self.git("push", "-q", "origin", "v0.2.2")
        self.git("tag", "-d", "v0.2.3")
        maintenance = self.git("-c", "user.email=fixture@example.invalid", "-c", "user.name=fixture",
                               "commit-tree", f"{self.feature}^{{tree}}", "-p", self.feature,
                               "-m", "fix: maintenance only", cwd=self.origin)
        self.git("-c", "user.email=fixture@example.invalid", "-c", "user.name=fixture",
                 "tag", "-f", "-a", "v0.2.3", "-m", "last release", maintenance, cwd=self.origin)
        self.git("tag", "-a", "v0.2.3", "-m", "stale local tag", self.fix)
        candidate = self.commit("perf(chat): draw long transcripts faster")
        self.git("push", "-q", "origin", "main")
        self.git("update-ref", "refs/remotes/origin/main", self.fix)
        self.bundle(candidate)
        self.git("config", "remote.origin.tagOpt", "--tags")
        local_refs = self.git("show-ref")
        remote_refs = self.git("show-ref", cwd=self.origin)
        dry = self.release("cut", "--commit", candidate, "--dry-run")
        self.assertEqual(dry.returncode, 0, dry.stderr)
        refs_after_dry_run = self.git("show-ref")
        self.assertEqual(self.git("show-ref", cwd=self.origin), remote_refs)
        normal = self.release("cut", "--commit", candidate)
        self.assertEqual(normal.returncode, 0, normal.stderr)
        metadata = json.loads((self.root / "bundles/0.2.4/release-metadata.json").read_text())
        self.assertEqual(metadata["notes"], "### Fixed\n- Something that broke\n\n### Faster\n- Draw long transcripts faster\n")
        dry_notes = dry.stdout.split(". Its notes:\n\n", 1)[1]
        self.assertEqual(dry_notes.splitlines()[:len(metadata["notes"].splitlines())],
                         [f"  {line}" for line in metadata["notes"].splitlines()])
        self.assertEqual(refs_after_dry_run, local_refs)
        self.assertEqual(self.git("show-ref", cwd=self.origin), remote_refs)

    def test_cuts_resolve_origin_main_without_updating_the_local_tracking_ref(self):
        tip = self.commit("fix: newest change on main")
        self.git("push", "-q", "origin", "main")
        self.git("update-ref", "refs/remotes/origin/main", self.fix)
        self.git("symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main")
        self.bundle(self.fix)
        self.bundle(tip)
        before = self.git("show-ref")

        for ref in ("origin/main", "origin/HEAD^0", "origin"):
            with self.subTest(ref=ref):
                dry = self.release("cut", "--commit", ref, "--dry-run")
                self.assertEqual(dry.returncode, 0, dry.stderr)
                self.assertIn(f"Dry run verified v0.2.4 from {tip}", dry.stdout)
                self.assertEqual(self.git("show-ref"), before)

        normal = self.release("cut", "--commit", "refs/remotes/origin/main")
        self.assertEqual(normal.returncode, 0, normal.stderr)
        self.assertEqual(self.git("rev-parse", "v0.2.4^{commit}"), tip)
        self.assertEqual(self.git("rev-parse", "refs/remotes/origin/main"), self.fix)

    def test_prepare_macos_resolves_the_zig_shim_before_packaging(self):
        self.tool(self.repo / "scripts/package-macos", PACKAGE_MACOS)
        (self.repo / "mise.toml").write_text('[tools]\nzig = "0.15.2"\n')
        shims = self.root / "shims"
        shims.mkdir()
        self.tool(shims / "zig", "#!/bin/sh\nexit 1\n")
        self.tool(self.bin / "pinned-zig", "#!/bin/sh\necho pinned-zig\n")
        pinned = self.root / "pinned"
        pinned.mkdir()
        (pinned / "zig").symlink_to(self.bin / "pinned-zig")
        mac_tools = self.host / ".cargo/bin"
        mac_tools.mkdir(parents=True)
        self.tool(mac_tools / "mise", f"""#!/bin/bash
[[ "$*" == 'exec zig@0.15.2 -- which zig' ]] || exit 1
printf '%s\n' '{pinned / "zig"}'
""")
        self.env["PATH"] = f"{shims}:{self.env['PATH']}"
        self.env["REQUIRE_PINNED_ZIG"] = "1"
        macos = self.commit("feat(release): build the macOS release")
        self.git("push", "-q", "origin", "main")

        result = self.release("prepare-macos", "--commit", macos, "--macos-host", "mac")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_prepare_macos_refreshes_checkout_timestamps_and_replaces_old_receipts(self):
        self.tool(self.repo / "scripts/package-macos", PACKAGE_MACOS)
        self.git("add", ".")
        date = "2001-02-03T00:00:00Z"
        subprocess.run(
            ["git", "-C", str(self.repo), "commit", "-qm", "feat(release): build the macOS release"],
            env=os.environ | {"GIT_AUTHOR_DATE": date, "GIT_COMMITTER_DATE": date}, check=True,
        )
        macos = self.git("rev-parse", "HEAD")
        self.git("push", "-q", "origin", "main")
        self.env["REQUIRE_FRESH_MACOS_SOURCE"] = "1"
        args = ("prepare-macos", "--commit", macos, "--macos-host", "mac")

        result = self.release(*args)
        self.assertEqual(result.returncode, 0, result.stderr)
        receipt = self.root / f"bundles/.prepared-macos/mac/0.2.4/{macos}/receipt"
        expected = receipt.read_text()
        receipt.write_text(expected.replace("source-export-version=2\n", ""))
        result = self.release(*args)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(receipt.read_text(), expected)
        self.assertEqual(sum(line.startswith("package-macos ") for line in self.log("calls.log")), 2)

    def test_prepare_macos_copies_disk_images_from_a_source_that_builds_them(self):
        self.tool(self.repo / "scripts/package-macos", PACKAGE_MACOS)
        (self.repo / "packaging/macos").mkdir(parents=True)
        self.tool(self.repo / "packaging/macos/first-launch", "#!/bin/sh\n")
        commit = self.commit("feat(release): build the macOS disk image")
        self.git("push", "-q", "origin", "main")
        bundles = self.root / "disk image & bundles"
        self.env["CAGENTS_RELEASE_BUNDLES"] = str(bundles)
        args = ("prepare-macos", "--commit", commit, "--macos-host", "mac")

        result = self.release(*args)
        self.assertEqual(result.returncode, 0, result.stderr)
        cache = bundles / f".prepared-macos/mac/0.2.4/{commit}"
        image = cache / "Cagents-0.2.4-arm64.dmg"
        alias = cache / "Cagents-arm64.dmg"
        self.assertEqual(alias.read_bytes(), image.read_bytes())
        self.assertIn(alias.name, (cache / "SHA256SUMS-macos").read_text())

        alias.write_bytes(b"damaged alias")
        result = self.release(*args)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(alias.read_bytes(), image.read_bytes())
        self.assertEqual(sum(line.startswith("package-macos ") for line in self.log("calls.log")), 2)

        self.bundle(commit)
        preview = self.release("cut", "--commit", commit, "--macos-host", "mac", "--dry-run")
        self.assertEqual(preview.returncode, 0, preview.stderr)
        self.assertIn(f"Using the prepared macOS release of {commit}", preview.stdout)

    def test_cut_reuses_only_the_prepared_mac_bundle_for_the_selected_commit(self):
        self.tool(self.repo / "scripts/package-macos", PACKAGE_MACOS)
        prepared = self.commit("feat(release): build the macOS release")
        later = self.commit("fix(release): change the release source")
        self.git("push", "-q", "origin", "main")
        self.bundle(prepared)

        first = self.release("prepare-macos", "--commit", prepared, "--macos-host", "mac")
        self.assertEqual(first.returncode, 0, first.stderr)
        self.assertIn(f"Prepared the macOS release of {prepared}", first.stdout)
        self.assertEqual(self.git("tag", "--list", "v0.2.4"), "")
        self.assertFalse((self.root / "bundles/0.2.4").exists())

        repeat = self.release("prepare-macos", "--commit", prepared, "--macos-host", "mac")
        self.assertEqual(repeat.returncode, 0, repeat.stderr)
        self.assertIn("already prepared", repeat.stdout)
        (self.root / "macos-damaged").touch()
        cut = self.release("cut", "--commit", prepared, "--macos-host", "mac", stdin="r\n")
        self.assertEqual(cut.returncode, 0, cut.stderr)
        self.assertIn(f"Using the prepared macOS release of {prepared}", cut.stdout)
        self.assertEqual(sum(line.startswith("package-macos ") for line in self.log("calls.log")), 1)

        self.bundle(later)
        wrong_commit = self.release("cut", "--commit", later, "--macos-host", "mac")
        self.assertNotEqual(wrong_commit.returncode, 0)
        self.assertIn("does not match its checksums", wrong_commit.stderr)
        self.assertEqual(self.git("rev-parse", "v0.2.4^{commit}"), prepared)

    def test_macos_preparations_on_two_aliases_keep_their_own_remote_assets(self):
        self.tool(self.repo / "scripts/package-macos", PACKAGE_MACOS)
        marker = self.repo / "macos-source-marker"
        marker.write_text("first commit\n")
        first_sha = self.commit("feat(release): package the first commit")
        marker.write_text("second commit\n")
        second_sha = self.commit("fix(release): package the second commit")
        self.git("push", "-q", "origin", "main")
        ready_path = self.root / "macos-copy-ready"
        resume_path = self.root / "macos-copy-resume"
        os.mkfifo(ready_path)
        os.mkfifo(resume_path)
        release = str(self.repo / "scripts/release")
        with (os.fdopen(os.open(ready_path, os.O_RDWR), "rb", buffering=0) as ready,
              os.fdopen(os.open(resume_path, os.O_RDWR), "wb", buffering=0) as resume,
              subprocess.Popen([release, "prepare-macos", "--commit", first_sha, "--macos-host", "mac-a"],
                               cwd=self.repo, env=self.env, stdout=subprocess.PIPE,
                               stderr=subprocess.PIPE, text=True) as first):
            try:
                self.assertTrue(select.select([ready], [], [], 10)[0], "first Mac package never reached transfer")
                self.assertEqual(ready.readline(), b"ready\n")
                second = self.release("prepare-macos", "--commit", second_sha, "--macos-host", "mac-b")
                self.assertEqual(second.returncode, 0, second.stderr)
            finally:
                resume.write(b"resume\n")
                _, first_error = first.communicate(timeout=HANG_GUARD)
            self.assertEqual(first.returncode, 0, first_error)

        cache = self.root / "bundles/.prepared-macos"
        for host, sha, marker in (("mac-a", first_sha, "first commit"), ("mac-b", second_sha, "second commit")):
            archive = cache / host / "0.2.4" / sha / "cagents-0.2.4-aarch64-apple-darwin.tar.gz"
            self.assertEqual(archive.read_text(), f"macOS archive 0.2.4\n{marker}\n")

    def test_cut_rebuilds_corrupt_prepared_mac_assets_before_signing(self):
        self.tool(self.repo / "scripts/package-macos", PACKAGE_MACOS)
        commit = self.commit("feat(release): build the macOS release")
        self.git("push", "-q", "origin", "main")
        self.bundle(commit)
        prepared = self.release("prepare-macos", "--macos-host", "mac")
        self.assertEqual(prepared.returncode, 0, prepared.stderr)
        cache = self.root / f"bundles/.prepared-macos/mac/0.2.4/{commit}"
        (cache / "install-macos.sh").write_text("another package's installer")
        with (cache / "SHA256SUMS-macos").open("w") as checksums:
            subprocess.run(["sha256sum", "cagents-0.2.4-aarch64-apple-darwin.tar.gz", "install-macos.sh"],
                           cwd=cache, stdout=checksums, check=True)

        cut = self.release("cut", "--key", str(self.root / "key"), "--macos-host", "mac")
        self.assertEqual(cut.returncode, 0, cut.stderr)
        self.assertIn("Building the macOS release", cut.stdout)
        self.assertEqual(sum(line.startswith("package-macos ") for line in self.log("calls.log")), 2)
        installer = self.root / "bundles/0.2.4/install-macos.sh"
        self.assertIn("DEFAULT_REPOSITORY=", installer.read_text())
        self.assertTrue((installer.parent / "release-metadata.json.sig").exists())

    def test_cut_for_actions_tags_the_chosen_commit_and_copies_and_signs_nothing(self):
        self.bundle(self.fix)
        result = self.release("cut", "--actions")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.git("rev-parse", "v0.2.4^{commit}"), self.fix)
        self.assertIn("Something people asked for", result.stdout)
        self.assertIn("scripts/release publish 0.2.4 --actions\n  scripts/release rehearse 0.2.4 --from-draft\n"
                      "  scripts/release publish 0.2.4 --actions", result.stdout)
        self.assertFalse((self.root / "bundles/0.2.4").exists())
        self.assertFalse(any(line.startswith("ssh-keygen") for line in self.log("calls.log")))
        # Actions signs; a local key has no place in it.
        refused = self.release("cut", "--actions", "--key", str(self.root / "key"))
        self.assertIn("drop --key", refused.stderr)

    def test_a_cut_that_drops_a_published_live_update_source_is_refused_before_anything_is_tagged(self):
        (self.root / "published-releases").write_text("v0.2.3\n")
        self.write_sources(10, retired=(9,))
        dropped = self.commit("fix(update): retire protocol 9")
        self.git("push", "-q", "origin", "main")
        self.bundle(dropped)
        key = str(self.root / "key")
        for args in (("cut", "--commit", dropped, "--key", key), ("cut", "--actions", "--commit", dropped),
                     ("cut", "--dry-run", "--commit", dropped), ("cut", "--wait")):
            with self.subTest(args=args):
                result = self.release(*args)
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn("v0.2.3 published protocol 9, which is retired in this release", result.stderr)
                self.assertIn("v0.2.4 drops a published live-update source. Keep each protocol above in "
                              "RELEASED_SOURCES", result.stderr)
                self.assertEqual(self.git("tag", "--list", "v0.2.4"), "")
                self.assertFalse((self.root / "bundles/0.2.4").exists())
                self.assertFalse(any(line.startswith("ssh-keygen") for line in self.log("calls.log")))
        # Refused before waiting for a prebuild of the tip.
        self.assertFalse(any(line.startswith("wait ") for line in self.log("prebuild.log")))
        # Pinning the published protocol lets the release through.
        self.write_sources(10, released=(9,))
        pinned = self.commit("fix(update): keep protocol 9 a live-update source")
        self.git("push", "-q", "origin", "main")
        self.bundle(pinned)
        result = self.release("cut", "--commit", pinned, "--key", key)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Every published release can start a live update by protocol", result.stdout)
        self.assertEqual(self.git("rev-parse", "v0.2.4^{commit}"), pinned)

    def test_release_acts_only_with_the_tooling_main_has_on_origin(self):
        # main's tooling moves on after this checkout last updated, as when a
        # newer refusal lands; the checkout still declares the same version.
        self.bundle(self.fix)
        other = self.root / "tooling-author"
        self.git("clone", "-q", "--branch", "main", str(self.origin), str(other))
        with (other / "scripts/real-release-actions").open("a") as script:
            script.write("# main refuses more now\n")
        self.git("-c", "user.name=t", "-c", "user.email=t@example.invalid",
                 "commit", "-qam", "fix(release): refuse more before tagging", cwd=other)
        self.git("push", "-q", "origin", "main", cwd=other)
        refs = self.git("for-each-ref")
        key = str(self.root / "key")
        stale = (("cut", "--actions", "--commit", self.fix), ("cut", "--commit", self.fix, "--key", key),
                 ("cut", "--dry-run", "--commit", self.fix), ("cut", "--wait"), ("build", "0.2.4"),
                 ("prepare-macos", "--commit", self.fix, "--macos-host", "mac"), ("rehearse", "0.2.4"),
                 ("rehearse", "0.2.4", "--from-draft"), ("publish", "0.2.4"),
                 ("publish", "0.2.4", "--actions", "--yes"), ("offer", "0.2.4", "--canaries", "passed.json"),
                 ("nightly", "0.2.4"))
        for args in stale:
            with self.subTest(args=args):
                result = self.release(*args, stdin="0.2.4\n")
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn("release tooling differs from main on origin", result.stderr)
                self.assertIn("  scripts/real-release-actions\n", result.stderr)
                self.assertIn(f"git -C {self.repo} worktree add --detach {self.repo}/.worktrees/release origin/main",
                              result.stderr)
                self.assertIn(f"  {self.repo}/.worktrees/release/scripts/release {' '.join(args)}\n", result.stderr)
                self.assertEqual(self.git("tag", "--list", "v0.2.4"), "")
                self.assertEqual(self.git("tag", "--list", "v0.2.4", cwd=self.origin), "")
                self.assertFalse((self.root / "bundles/0.2.4").exists())
                for log in ("ssh.log", "gh.log", "calls.log", "prebuild.log", "sentinel.log"):
                    self.assertEqual(self.log(log), [], log)
        # It read main without moving this checkout's refs.
        self.assertEqual(self.git("for-each-ref"), refs)

        # Up to date with main, it tags; an uncommitted edit to the tooling is
        # refused like an older copy, and nothing is pushed.
        self.git("pull", "-q", "--ff-only", "origin", "main")
        result = self.release("cut", "--actions", "--commit", self.fix)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.git("rev-parse", "v0.2.4^{commit}"), self.fix)
        self.complete(self.fix)
        metadata = self.repo / "scripts/release-metadata"
        original = metadata.read_bytes()
        metadata.write_bytes(original + b"# an unreviewed local change\n")
        result = self.release("publish", "0.2.4", "--actions", "--yes")
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn("  scripts/release-metadata\n", result.stderr)
        self.assertEqual(self.git("tag", "--list", "v0.2.4", cwd=self.origin), "")
        self.assertFalse(any(line.startswith("release-actions admit") for line in self.log("calls.log")))
        metadata.write_bytes(original)
        # An untracked file there could shadow a module the tooling imports.
        stray = self.repo / "scripts/json.py"
        stray.write_text("raise SystemExit('not the standard library')\n")
        result = self.release("publish", "0.2.4", "--actions", "--yes")
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn("  scripts/json.py\n", result.stderr)
        stray.unlink()
        # Without main to compare with, nothing is done either.
        self.env["FIXTURE_ORIGIN_DOWN"] = "1"
        self.tool(self.bin / "git", """#!/bin/bash
[[ -z ${FIXTURE_ORIGIN_DOWN:-} || ${3:-} != ls-remote ]] || { echo 'fixture: origin unreachable' >&2; exit 128; }
exec /usr/bin/git "$@"
""")
        result = self.release("publish", "0.2.4", "--actions", "--yes")
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn("cannot read main on origin to compare this checkout's release tooling with it", result.stderr)
        self.assertEqual(self.git("tag", "--list", "v0.2.4", cwd=self.origin), "")
        del self.env["FIXTURE_ORIGIN_DOWN"]
        result = self.release("publish", "0.2.4", "--actions", "--yes")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("Pushed v0.2.4", result.stdout)
        self.assertEqual(self.git("rev-parse", "v0.2.4^{commit}", cwd=self.origin), self.fix)

    def test_bump_and_feed_run_with_any_tooling(self):
        # Neither acts on a release: bump edits this checkout's manifests and
        # feed reads a signed bundle into a file feed for a rehearsal.
        self.cut_signed()
        with (self.repo / "scripts/release-github-tags.sh").open("a") as script:
            script.write("# a local change\n")
        feed = self.root / "feed"
        result = self.release("feed", "0.2.4", "--feed", str(feed))
        self.assertEqual(result.returncode, 0, result.stderr)
        result = self.release("bump", "0.2.5")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("release tooling", result.stderr)

    def test_explicit_actions_cut_uses_the_tested_commit_even_without_a_fw16_bundle(self):
        self.github_rust_run(self.feature)
        result = self.release("cut", "--actions", "--commit", self.feature)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.git("rev-parse", "v0.2.4^{commit}"), self.feature)
        self.assertEqual(self.log("ssh.log"), [])
        self.assertEqual(self.log("sentinel.log"), [])
        self.assertEqual(self.log("prebuild.log"), [])
        self.assertFalse((self.root / "bundles/0.2.4").exists())

    def test_explicit_actions_cut_refuses_failed_missing_or_incomplete_github_runs(self):
        args = ("cut", "--actions", "--commit", self.feature)
        for case, setup in (
            ("missing", lambda: None),
            ("failed", lambda: self.github_rust_run(self.feature, passed=False)),
            ("four_lanes", lambda: self.github_rust_run(
                self.feature, lanes=dict.fromkeys(("cli", "editor", "ui", "host"), "success"))),
            ("other_sha", lambda: self.github_rust_run(self.fix)),
        ):
            with self.subTest(case=case):
                (self.root / "rust-runs").unlink(missing_ok=True)
                setup()
                result = self.release(*args)
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn(f"no passing GitHub Rust verdict for {self.feature}", result.stderr)
                self.assertEqual(self.log("ssh.log"), [])
                self.assertEqual(self.git("tag", "--list", "v0.2.4"), "")

    def test_publish_in_actions_pushes_the_tag_and_waits_for_the_draft(self):
        self.bundle(self.fix)
        self.complete(self.fix)
        self.assertEqual(self.release("cut", "--actions").returncode, 0)
        self.git("push", "-q", "origin", "main")
        (self.root / "ssh.log").unlink(missing_ok=True)
        (self.root / "sentinel.log").unlink(missing_ok=True)
        self.assertIn("not pushed", self.release("publish", "0.2.4", "--actions", stdin="0.2.3\n").stderr)
        self.assertEqual(self.git("tag", "--list", "v0.2.4", cwd=self.origin), "")
        result = self.release("publish", "0.2.4", "--actions", "--yes")
        # Pushed, not published: it says what to do next, and is not done.
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("release-actions admit v0.2.4 public=ssh-ed25519 FIXTURE", self.log("calls.log"))
        self.assertEqual(self.log("ssh.log"), [])
        self.assertEqual(self.log("sentinel.log"), [])
        self.assertTrue((self.root / "statuses" / self.fix).exists())
        self.assertEqual(self.git("rev-parse", "v0.2.4^{commit}", cwd=self.origin), self.fix)
        self.assertIn("scripts/release rehearse 0.2.4 --from-draft\n  scripts/release publish 0.2.4 --actions",
                      result.stdout)
        # Nothing is published here, and main keeps its version until Actions publishes.
        self.assertFalse(any(line.startswith(("publish-release", "land-pr")) for line in self.log("calls.log")))
        result = self.release("publish", "0.2.4", "--actions", "--yes")
        self.assertEqual(result.returncode, 1)
        self.assertIn("is pushed and has no draft yet", result.stderr)
        # Already offered to everybody, only main's next version can be left.
        self.state("published")
        result = self.release("publish", "0.2.4", "--actions", "--yes")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("published already", result.stdout)
        self.assertIn("scripts/release offer 0.2.4 starts the next version", result.stdout)
        self.assertFalse(any(line.startswith("land-pr") for line in self.log("calls.log")))

    def test_actions_release_refuses_a_new_version_from_before_the_combined_workflow(self):
        self.set_version("0.2.5")
        before = self.commit("chore(release): start 0.2.5")
        self.git("push", "-q", "origin", "main")
        refused = self.release("cut", "--actions", "--commit", before)
        self.assertIn("predates the combined desktop Release workflow", refused.stderr)
        self.assertEqual(self.git("tag", "--list", "v0.2.5"), "")

        self.git("tag", "-a", "v0.2.5", "-m", "old source", before)
        refused = self.release("publish", "0.2.5", "--actions", "--yes")
        self.assertIn("predates the combined desktop Release workflow", refused.stderr)
        self.assertEqual(self.git("tag", "--list", "v0.2.5", cwd=self.origin), "")

        self.git("push", "-q", "origin", "v0.2.5")
        self.state("draft")
        refused = self.release("publish", "0.2.5", "--actions", "--yes")
        self.assertIn("predates the combined desktop Release workflow", refused.stderr)
        self.assertFalse(any(line.startswith("publish-release") for line in self.log("calls.log")))
        self.assertFalse(any(line.startswith("run list") for line in self.log("gh.log")))
        self.git("push", "-q", "origin", ":refs/tags/v0.2.5")

        workflow = self.repo / ".github/workflows/release.yml"
        workflow.parent.mkdir(parents=True)
        shutil.copy2(ROOT / ".github/workflows/release.yml", workflow)
        complete = self.commit("feat(release): build both desktop packages")
        self.git("push", "-q", "origin", "main")
        self.verdict(complete)
        result = self.release("cut", "--actions", "--commit", complete)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.git("rev-parse", "v0.2.5^{commit}"), complete)
        result = self.release("publish", "0.2.5", "--actions", "--yes")
        self.assertIn("no rehearsal of v0.2.5's draft has passed", result.stderr)
        self.assertTrue(any(line.startswith("run list") for line in self.log("gh.log")))

    def drafted(self):
        """Tags a commit of trust generation 2 for Actions, pushes the tag as
        publish --actions does, and leaves the release the workflow would
        have signed as its draft, every file under its published name."""
        feed = self.repo / "src/update/feed.rs"
        feed.parent.mkdir(parents=True, exist_ok=True)
        feed.write_text("const GENERATION: usize = 2;\n")
        sha = self.commit("feat(update): trust generations")
        self.git("push", "-q", "origin", "main")
        dist = self.bundle(sha)
        result = self.release("cut", "--actions", "--commit", sha)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.git("push", "-q", "origin", "v0.2.4")
        draft = self.root / "drafts/v0.2.4"
        draft.mkdir(parents=True)
        for path in dist.iterdir():
            name = "release-metadata-2.json" if path.name == "release-metadata.json" else path.name
            shutil.copyfile(path, draft / name)
        (draft / "release-metadata-2.json.sig").write_text("signature\n")
        # What generation 1 builds read: the release that began generation 2.
        (draft / "release-metadata.json").write_text('{"version": "0.2.4"}\n')
        (draft / "release-metadata.json.sig").write_text("bridge signature\n")
        self.state("draft")
        return draft

    def test_a_draft_is_rehearsed_as_github_serves_it_and_its_pass_names_its_metadata(self):
        draft = self.drafted()
        result = self.release("rehearse", "0.2.4", "--from-draft")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Rehearsing the update from 0.2.3 to 0.2.4 as drafted on GitHub", result.stdout)
        # The host fetched what the updater reads of the draft; nothing went from here.
        self.assertIn("release download v0.2.4 -R CarsonBurke/cagents", "\n".join(self.log("gh.log")))
        self.assertEqual((self.root / "proved-archive").read_bytes(),
                         (draft / f"cagents-0.2.4-{TARGET}.tar.gz").read_bytes())
        feed = self.host / ".cache/cagents-release-rehearsal/feed-0.2.4"
        served = self.log("prove-feed.log")
        self.assertIn(f"feed {feed} offers v0.2.4", served)
        self.assertEqual([line for line in served if " latest " in line],
                         [f"feed {feed} latest {name}" for name in ("release-metadata-2.json", "release-metadata-2.json.sig",
                                                                     "release-metadata.json", "release-metadata.json.sig")])
        # The pass names the metadata it updated to, as the draft serves it.
        digest = hashlib.sha256((draft / "release-metadata-2.json").read_bytes()).hexdigest()
        passed = (self.host / ".cache/cagents-release-rehearsal/passed-0.2.4.txt").read_text().splitlines()
        tagged = self.git("rev-parse", "v0.2.4^{commit}")
        self.assertEqual(passed[:3], [f"Rehearsed metadata: sha256 {digest}", "Rehearsed from: 0.2.3",
                                      f"Rehearsed harness: {tagged}"])
        self.assertIn('"failures": []', "\n".join(passed))
        self.assertIn(f"run list -R CarsonBurke/cagents --workflow release.yml --branch v0.2.4 --event push --limit 1 "
                      f"--json databaseId,status,conclusion,url", self.log("gh.log"))

    def test_draft_can_use_a_descendant_harness_with_the_tagged_bundle(self):
        draft = self.drafted()
        tagged = self.git("rev-parse", "v0.2.4^{commit}")
        # The trust generation changes after the cut.
        (self.repo / "src/update/feed.rs").write_text("const GENERATION: usize = 3;\n")
        harness = self.commit("fix(rehearsal): support newer bundles")
        self.git("push", "-q", "origin", "main")
        metadata = draft / "release-metadata-2.json"
        signed_bytes = metadata.read_bytes()
        digest = hashlib.sha256(signed_bytes).hexdigest()
        command = ("rehearse", "0.2.4", "--from-draft", "--harness", harness)

        metadata.write_text(json.dumps(json.loads(signed_bytes) | {"source_commit": harness}))
        refused = self.release(*command)
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn(f"release-metadata-2.json is not 0.2.4's from {tagged}", refused.stderr)
        self.assertEqual(self.log("prove-heads.log"), [])
        metadata.write_bytes(signed_bytes)

        result = self.release(*command)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"Using harness {harness} for release commit {tagged}", result.stdout)
        self.assertIn(" --button --app --restart ", self.log("prove.log")[-1])  # the tag has no walk of its own
        self.assertEqual(self.log("prove-heads.log"), [harness])
        self.assertEqual(metadata.read_bytes(), signed_bytes)
        self.assertEqual(json.loads(signed_bytes)["source_commit"], tagged)
        self.assertEqual((self.root / "proved-archive").read_bytes(),
                         (draft / f"cagents-0.2.4-{TARGET}.tar.gz").read_bytes())
        passed = (self.host / ".cache/cagents-release-rehearsal/passed-0.2.4.txt").read_text().splitlines()
        self.assertEqual(passed[:3], [f"Rehearsed metadata: sha256 {digest}", "Rehearsed from: 0.2.3",
                                      f"Rehearsed harness: {harness}"])
        published = self.release("publish", "0.2.4", "--actions", "--yes")
        self.assertEqual(published.returncode, 0, published.stderr)
        self.assertIn(f"Rehearsal used harness {harness}.", published.stdout)
        self.assertIn(f"publish-release --version 0.2.4 --promote {digest}", self.log("calls.log"))

    def test_a_later_harness_goes_through_the_app_as_the_tagged_commit_does(self):
        walk = self.repo / "scripts/prove_update_app.py"
        walk.write_text("old names\n")
        self.fix = self.commit("feat: name the controls")
        self.drafted()
        walk.write_text("new names\n")
        harness = self.commit("feat: name them otherwise")
        self.git("push", "-q", "origin", "main")
        for extra, copied in (((), False), (("--harness", harness), True)):
            (self.root / "prove-status").write_text("1")
            self.assertNotEqual(self.release("rehearse", "0.2.4", "--from-draft", *extra).returncode, 0)
            failed = self.host / ".cache/cagents-release-rehearsal/failed-0.2.4"
            self.assertIn(f" --app {failed}/walk.py --restart " if copied else " --app --restart ", self.log("prove.log")[-1])
            self.assertEqual((failed / "walk.py").exists(), copied)
        self.assertEqual((failed / "walk.py").read_text(), "old names\n")

    def test_previous_harness_option_spelling_uses_the_same_validation(self):
        self.drafted()
        result = self.release("rehearse", "0.2.4", "--from-draft", "--harness-commit", self.fix)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"--harness {self.fix} must descend from v0.2.4", result.stderr)
        self.assertEqual(self.log("prove.log"), [])

    def test_harness_override_requires_a_full_descendant_commit_and_a_draft(self):
        self.drafted()
        (self.repo / "unmerged-harness").write_text("not on main\n")
        unmerged = self.commit("fix(rehearsal): unmerged harness")
        ssh_calls = self.log("ssh.log")
        for options, error in (
            (("--from-draft", "--harness", self.fix[:7]), "requires a full commit SHA"),
            (("--from-draft", "--harness", "f" * 40), "does not name a local commit"),
            (("--from-draft", "--harness", self.fix), "must descend from v0.2.4"),
            (("--from-draft", "--harness", unmerged), "must be on origin/main"),
            (("--harness", self.fix), "requires rehearse --from-draft"),
        ):
            with self.subTest(options=options):
                result = self.release("rehearse", "0.2.4", *options)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(error, result.stderr)
                self.assertEqual(self.log("ssh.log"), ssh_calls)
        self.assertEqual(self.log("prove.log"), [])

    def test_a_draft_is_rehearsed_only_once_the_workflow_has_finished_it(self):
        self.drafted()
        runs = self.root / "runs"
        (self.root / "run-jobs-7").write_text('{"jobs": []}')
        url = "https://github.com/CarsonBurke/cagents/actions/runs/7"
        for run, said in ((f'[{{"status": "in_progress", "conclusion": "", "url": "{url}"}}]',
                           f"the release workflow run of v0.2.4 is still in_progress: its draft is not finished yet ({url})"),
                          (f'[{{"databaseId": 7, "status": "completed", "conclusion": "failure", "url": "{url}"}}]',
                           f"the release workflow run of v0.2.4 ended failure, so its draft is missing, or may be "
                           f"incomplete or unverified; rerun all its jobs: gh run rerun 7 "
                           f"-R CarsonBurke/cagents ({url}). "),
                          ("[]", "no release workflow run of v0.2.4 is found")):
            runs.write_text(run)
            for command in (("rehearse", "0.2.4", "--from-draft"), ("publish", "0.2.4", "--actions", "--yes")):
                result = self.release(*command)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(said, result.stderr)
        self.assertEqual(self.log("prove.log"), [])
        self.assertFalse(any(line.startswith("publish-release") for line in self.log("calls.log")))

    def test_draft_metadata_of_another_version_or_commit_is_not_rehearsed(self):
        draft = self.drafted()
        metadata = draft / "release-metadata-2.json"
        original = json.loads(metadata.read_text())
        for changed in ({"version": "0.2.5"}, {"source_commit": self.fix}):
            metadata.write_text(json.dumps(original | changed))
            result = self.release("rehearse", "0.2.4", "--from-draft")
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(f"release-metadata-2.json is not 0.2.4's from {self.git('rev-parse', 'v0.2.4^{commit}')}",
                          result.stderr)
        self.assertEqual(self.log("prove.log"), [])

    def test_the_state_of_the_release_is_read_not_guessed(self):
        self.drafted()
        (self.root / "view-fails").touch()
        for command in (("rehearse", "0.2.4", "--from-draft"), ("publish", "0.2.4", "--actions", "--yes")):
            self.assertIn("cannot read the release v0.2.4 on GitHub: HTTP 502: Bad Gateway", self.release(*command).stderr)
        (self.root / "view-fails").unlink()
        self.state("published")
        self.assertIn("v0.2.4 is published already; there is no draft to rehearse",
                      self.release("rehearse", "0.2.4", "--from-draft").stderr)

    def test_publish_in_actions_publishes_the_draft_only_once_its_rehearsal_passed(self):
        draft = self.drafted()
        refused = self.release("publish", "0.2.4", "--actions", "--yes")
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn("no rehearsal of v0.2.4's draft has passed on fw16, so it is not published; "
                      "rehearse it: scripts/release rehearse 0.2.4 --from-draft", refused.stderr)
        self.assertEqual(self.release("rehearse", "0.2.4", "--from-draft").returncode, 0)
        self.assertIn("not published", self.release("publish", "0.2.4", "--actions", stdin="0.2.3\n").stderr)
        self.assertFalse(any(line.startswith(("publish-release", "land-pr")) for line in self.log("calls.log")))
        # A release published since makes it an update from something else.
        (self.root / "published").write_text("v0.2.2\n")
        self.assertIn("was rehearsed updating from 0.2.3, but the newest published release is now 0.2.2; "
                      "rehearse it again", self.release("publish", "0.2.4", "--actions", "--yes").stderr)
        (self.root / "published").unlink()
        # Older receipts implicitly used the tag's harness.
        receipt = self.host / ".cache/cagents-release-rehearsal/passed-0.2.4.txt"
        receipt.write_text("".join(line for line in receipt.read_text().splitlines(keepends=True)
                                   if not line.startswith("Rehearsed harness:")))
        result = self.release("publish", "0.2.4", "--actions", "--yes")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"Rehearsal used harness {self.git('rev-parse', 'v0.2.4^{commit}')}.", result.stdout)
        digest = hashlib.sha256((draft / "release-metadata-2.json").read_bytes()).hexdigest()
        self.assertIn(f"publish-release --version 0.2.4 --promote {digest}", self.log("calls.log"))
        # A prerelease now: the rehearsed metadata is what the canaries are to run.
        self.assertIn(f'"metadata_sha256": "{digest}"', result.stdout)
        self.assertFalse(any(line.startswith("land-pr") for line in self.log("calls.log")))
        passed = self.canaries(digest)
        result = self.release("offer", "0.2.4", "--canaries", passed, "--yes")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"publish-release --version 0.2.4 --offer {digest} --canaries {passed}",
                      self.log("calls.log"))
        self.assertIn(self.landing(), self.log("calls.log"))

    def test_a_failed_rehearsal_withdraws_an_earlier_pass(self):
        self.drafted()
        self.assertEqual(self.release("rehearse", "0.2.4", "--from-draft").returncode, 0)
        self.prove_fails("gone")
        self.assertNotEqual(self.release("rehearse", "0.2.4", "--from-draft").returncode, 0)
        self.assertIn("no rehearsal", self.release("publish", "0.2.4", "--actions", "--yes").stderr)
        self.assertFalse(any(line.startswith("publish-release") for line in self.log("calls.log")))

    def test_publish_requires_the_tag_or_a_rehearsed_descendant_on_main(self):
        self.drafted()
        self.assertEqual(self.release("rehearse", "0.2.4", "--from-draft").returncode, 0)
        receipt = self.host / ".cache/cagents-release-rehearsal/passed-0.2.4.txt"
        lines = receipt.read_text().splitlines()
        (self.repo / "unmerged-harness").write_text("not on main\n")
        unmerged = self.commit("fix(rehearsal): unmerged harness")
        for harness, error in (
            (self.fix, "must descend from v0.2.4"),
            (unmerged, "must be on origin/main"),
            ("f" * 40, "does not name a local commit"),
            ("invalid", "has an invalid harness commit"),
        ):
            with self.subTest(harness=harness):
                receipt.write_text("\n".join([*lines[:2], f"Rehearsed harness: {harness}", *lines[3:]]) + "\n")
                result = self.release("publish", "0.2.4", "--actions", "--yes")
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(error, result.stderr)
                self.assertFalse(any(line.startswith("publish-release") for line in self.log("calls.log")))

    def test_rehearsing_a_draft_needs_the_draft(self):
        self.bundle(self.fix)
        self.assertEqual(self.release("cut", "--actions").returncode, 0)
        refused = self.release("rehearse", "0.2.4", "--from-draft")
        self.assertIn("v0.2.4 has no draft release to rehearse", refused.stderr)
        self.assertEqual(self.log("prove.log"), [])

    def test_publish_in_actions_pushes_nothing_the_workflow_would_not_sign(self):
        self.bundle(self.fix)
        self.complete(self.fix)
        self.assertEqual(self.release("cut", "--actions").returncode, 0)
        (self.root / "admit-sign").write_text("false\n")
        result = self.release("publish", "0.2.4", "--actions", "--yes")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"would not sign v0.2.4, so nothing is pushed; cut and sign it here: "
                      f"scripts/release cut --commit {self.fix} --key KEY", result.stderr)
        (self.root / "variables-fail").touch()
        self.assertIn("cannot read the repository variables", self.release("publish", "0.2.4", "--actions", "--yes").stderr)
        (self.root / "variables-fail").unlink()
        (self.root / "admit-refuses").touch()
        result = self.release("publish", "0.2.4", "--actions", "--yes")
        self.assertIn("refused by the fixture", result.stderr)
        self.assertIn("would refuse v0.2.4; nothing is pushed", result.stderr)
        self.assertEqual(self.git("tag", "--list", "v0.2.4", cwd=self.origin), "")

    def test_publish_in_actions_refuses_to_push_without_a_passing_github_rust_run(self):
        self.bundle(self.fix)
        self.complete(self.fix)
        self.assertEqual(self.release("cut", "--actions").returncode, 0)
        (self.root / "rust-runs").unlink(missing_ok=True)
        self.github_rust_run(self.fix, passed=False)
        result = self.release("publish", "0.2.4", "--actions", "--yes")
        self.assertIn(f"{self.fix} has no passing GitHub Rust run covering all six lanes", result.stderr)
        self.assertFalse((self.root / "statuses").exists())
        self.assertEqual(self.git("tag", "--list", "v0.2.4", cwd=self.origin), "")

        (self.root / "rust-runs").unlink(missing_ok=True)
        self.github_rust_run(self.fix, passed=True)
        (self.root / "status-write-fails").touch()
        result = self.release("publish", "0.2.4", "--actions", "--yes")
        self.assertIn(f"cannot record the GitHub test status for {self.fix} on GitHub", result.stderr)
        self.assertEqual(self.git("tag", "--list", "v0.2.4", cwd=self.origin), "")

    def test_publish_in_actions_checks_github_tests_for_an_already_pushed_tag(self):
        self.bundle(self.fix)
        self.assertEqual(self.release("cut", "--actions").returncode, 0)
        self.git("push", "-q", "origin", "main", "v0.2.4")
        tag = self.git("rev-parse", "v0.2.4")
        self.assertFalse((self.root / "statuses").exists())
        (self.root / "sentinel.log").unlink(missing_ok=True)

        (self.root / "rust-runs-fail").touch()
        result = self.release("publish", "0.2.4", "--actions", "--yes")
        self.assertIn("cannot verify the GitHub test status", result.stderr)
        self.assertEqual(self.log("sentinel.log"), [])
        (self.root / "rust-runs-fail").unlink()

        # When GitHub's 6-lane Rust run passed, the pushed tag only waits for its draft.
        result = self.release("publish", "0.2.4", "--actions", "--yes")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("v0.2.4 is pushed and has no draft yet", result.stderr)
        self.assertEqual(self.git("rev-parse", "v0.2.4", cwd=self.origin), tag)

        # Without a passing 6-lane Rust run, it fails directly without admitting or recording.
        (self.root / "rust-runs").unlink(missing_ok=True)
        (self.root / "calls.log").unlink(missing_ok=True)
        result = self.release("publish", "0.2.4", "--actions", "--yes")
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"{self.fix} has no passing GitHub Rust run covering all six lanes", result.stderr)
        self.assertIn(f"v0.2.4 is pushed and {self.fix} has no passing GitHub Rust run yet", result.stderr)
        self.assertEqual([line for line in self.log("calls.log") if "admit" in line or "record-tests" in line], [])
        self.assertFalse((self.root / "statuses").exists())

        self.git("tag", "-fa", "v0.2.4", "-m", "a different commit", self.feature)
        result = self.release("publish", "0.2.4", "--actions", "--yes")
        self.assertIn(f"on origin points at {self.fix}, while the local tag points at {self.feature}", result.stderr)
        self.assertFalse((self.root / "statuses" / self.feature).exists())

    def test_a_tag_pushed_but_never_published_is_cut_here_from_the_same_tag(self):
        self.bundle(self.fix)
        self.assertEqual(self.release("cut", "--actions").returncode, 0)
        self.git("push", "-q", "origin", "main", "v0.2.4")
        pushed = self.git("rev-parse", "v0.2.4", cwd=self.origin)
        # Another tag object of the same name here gives way to origin's.
        self.git("tag", "-d", "v0.2.4")
        self.git("tag", "-a", "v0.2.4", "-m", "another", self.fix)
        result = self.release("cut", "--commit", self.fix, "--key", str(self.root / "key"))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("cutting it here, from the same tag", result.stdout)
        self.assertEqual(self.git("rev-parse", "v0.2.4"), pushed)
        self.assertTrue((self.root / "bundles/0.2.4").is_dir())

    def test_a_tag_pushed_at_another_commit_is_not_cut_again(self):
        self.bundle(self.feature)
        self.bundle(self.fix)
        self.git("push", "-q", "origin", "main")
        self.git("tag", "-a", "v0.2.4", "-m", "v0.2.4", self.feature)
        self.git("push", "-q", "origin", "v0.2.4")
        self.git("tag", "-d", "v0.2.4")
        result = self.release("cut", "--commit", self.fix, "--key", str(self.root / "key"))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"on origin at {self.feature} but not published", result.stderr)
        self.assertIn(f"scripts/release cut --commit {self.feature} --key KEY", result.stderr)

    def qualification(self, run_id, sha, platforms, files="success"):
        """A Release run on main that built `sha` for `platforms`, whose files job ended `files`.
        It keeps a complete bundle if it built both and that job passed."""
        kept = [f"qualified-{platform}-1" for platform in platforms]
        if len(platforms) == 2 and files == "success":
            kept += ["qualified-release-1", "qualified-release-metadata-1"]
        (self.root / f"qualified-artifacts-{run_id}").write_text(json.dumps({"artifacts": [{
            "id": run_id * 10 + idx,
            "name": name,
            "expired": False,
            "workflow_run": {
                "id": run_id,
                "repository_id": 94,
                "head_repository_id": 94,
                "head_sha": sha,
                "head_branch": "main",
            },
        } for idx, name in enumerate(kept, start=1)]}))
        (self.root / f"run-jobs-{run_id}").write_text(json.dumps({"jobs": [
            {"name": "Compress the files updates fetch", "status": "completed", "conclusion": files, "head_sha": sha}]}))
        return {
            "id": run_id,
            "run_attempt": 1,
            "path": ".github/workflows/release.yml",
            "head_branch": "main",
            "event": "workflow_dispatch",
            "status": "completed",
            "conclusion": files,
            "head_sha": sha,
            "display_title": "Release",
            "repository": {"id": 94},
            "head_repository": {"id": 94},
        }

    def complete(self, *commits):
        """GitHub keeps a complete bundle of each of `commits`, oldest first."""
        (self.root / "qualified-runs").write_text(json.dumps({"workflow_runs": [
            self.qualification(100 + idx, sha, ("linux", "macos")) for idx, sha in enumerate(commits)]}))

    def test_a_commit_without_a_complete_bundle_is_neither_picked_nor_pushed(self):
        checked = self.commit("feat(update): fetch only what changed")
        failed = self.commit("fix(editor): a name release-files refuses")
        self.git("push", "-q", "origin", "main")
        for sha in (checked, failed):
            self.verdict(sha)
        page = "https://github.com/CarsonBurke/cagents/actions/runs/"
        both = ("linux", "macos")

        def runs(*newest):
            (self.root / "qualified-runs").write_text(json.dumps(
                {"workflow_runs": [self.qualification(11, checked, both), self.qualification(12, failed, *newest)]}))

        runs(both, "failure")
        why = f'the job "Compress the files updates fetch" of its qualification run ended failure ({page}12)'
        behind = self.release("cut", "--actions")
        self.assertIn(f"GitHub Actions has not qualified {failed[:12]}: {why}.\n", behind.stdout)
        self.assertIn(f"run with --wait to release main's tip, or --commit {checked} to release this bundle", behind.stderr)

        # Named all the same, the cut says that it will not be pushed, and publish does not push it.
        cut = self.release("cut", "--actions", "--commit", failed)
        self.assertEqual(cut.returncode, 0, cut.stderr)
        self.assertIn(f"{failed} has no complete bundle: {why}", cut.stderr)
        self.assertIn("scripts/release publish pushes v0.2.4 only after that.", cut.stderr)

        def refused(why):
            result = self.release("publish", "0.2.4", "--actions", "--yes")
            self.assertEqual(result.returncode, 1, result.stdout)
            self.assertIn(f"{failed} has no complete bundle: {why}", result.stderr)
            self.assertIn(f"gh workflow run release.yml -R CarsonBurke/cagents --ref main -f commit={failed}", result.stderr)
            self.assertIn("nothing is pushed", result.stderr)
            self.assertEqual(self.git("tag", "--list", "v0.2.4", cwd=self.origin), "")

        refused(why)
        # Neither is one whose run got no Mac.
        runs(("linux",))
        refused(f"its qualification run made no Apple Silicon bundle ({page}12)")

        # A run that makes it is all it lacked.
        runs(both)
        pushed = self.release("publish", "0.2.4", "--actions", "--yes")
        self.assertIn("Pushed v0.2.4", pushed.stdout, pushed.stderr)
        self.assertEqual(self.git("rev-parse", "v0.2.4^{commit}", cwd=self.origin), failed)

    def test_cut_for_actions_prefers_qualified_actions_bundles_over_missing_local_prebuild(self):
        # Neither commit has a local fw16 prebuild bundle or fw16 verdict, only passing GitHub Rust runs.
        for sha in (self.feature, self.fix):
            self.github_rust_run(sha, passed=True)

        # Tip (self.fix) has both Linux and macOS qualified on Actions, even with zero local fw16 prebuilds.
        (self.root / "qualified-runs").write_text(json.dumps({
            "workflow_runs": [
                self.qualification(11, self.feature, ("linux", "macos")),
                self.qualification(12, self.fix, ("linux", "macos")),
            ]
        }))
        result = self.release("cut", "--actions")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Linux and Apple Silicon bundles ready", result.stdout)
        self.assertEqual(self.git("rev-parse", "v0.2.4^{commit}"), self.fix)
        self.assertEqual(self.log("ssh.log"), [])
        self.assertFalse(any(line.startswith("pin ") for line in self.log("prebuild.log")))

        # A failing GitHub Rust run on tip must NOT be selected; cut falls back to behind > 0
        # without falsely printing "Selected GitHub Actions qualified commit".
        self.git("tag", "-d", "v0.2.4")
        (self.root / "rust-runs").unlink()
        self.github_rust_run(self.feature, passed=True)
        self.github_rust_run(self.fix, passed=False)
        behind = self.release("cut", "--actions")
        self.assertNotEqual(behind.returncode, 0)
        self.assertIn(f"--commit {self.feature}", behind.stderr)
        self.assertNotIn("Selected GitHub Actions qualified commit", behind.stdout)
        self.assertEqual(self.log("ssh.log"), [])

        # --wait does not ask which commits have bundles, only at the end whether its own does, and never
        # prints a stale selection.
        (self.root / "gh.log").unlink(missing_ok=True)
        self.verdict(self.fix, passed=True)
        self.bundle(self.fix, where=self.root / "waiting")
        waited = self.release("cut", "--actions", "--wait")
        self.assertEqual(waited.returncode, 0, waited.stderr)
        self.assertEqual(self.git("rev-parse", "v0.2.4^{commit}"), self.fix)
        self.assertNotIn("Selected GitHub Actions qualified commit", waited.stdout)
        self.assertEqual(sum("release.yml/runs" in line for line in self.log("gh.log")), 1)

    def test_a_cut_that_cannot_ask_github_what_is_qualified_says_so(self):
        self.bundle(self.fix)
        result = self.release("cut", "--actions")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("release-actions: cannot list the qualification runs of main\n", result.stderr)
        self.assertIn("cannot tell what GitHub Actions has qualified; going on with the bundles on ", result.stderr)
        self.assertEqual(self.git("rev-parse", "v0.2.4^{commit}"), self.fix)

    def test_a_release_run_that_did_not_succeed_left_no_draft_to_rely_on(self):
        self.drafted()
        page = "https://github.com/CarsonBurke/cagents/actions/runs/77"

        def rehearse(conclusion, *jobs):
            (self.root / "runs").write_text(json.dumps([
                {"databaseId": 77, "status": "completed", "conclusion": conclusion, "url": page}]))
            if jobs:
                (self.root / "run-jobs-77").write_text(json.dumps({"jobs": [
                    {"name": name, "status": "completed", "conclusion": ended} for name, ended in jobs]}))
            return self.release("rehearse", "0.2.4", "--from-draft")

        # It is refused when GitHub does not say which of its jobs ran.
        self.assertIn(f"cannot read the jobs of the release workflow run of v0.2.4 ({page})", rehearse("cancelled").stderr)
        said = 'the release workflow run of v0.2.4 ended failure ("Sign the metadata" ended failure), so its draft is missing'
        self.assertIn(said, rehearse("failure", ("Admit the tag", "success"), ("Sign the metadata", "failure"),
                                     ("Leave the release as a draft", "skipped")).stderr)
        # Whatever job it was, and even if a draft was left.
        for conclusion in ("failure", "cancelled"):
            refused = rehearse(conclusion, ("Admit the tag", conclusion), ("Leave the release as a draft", "success"))
            self.assertEqual(refused.returncode, 1)
            self.assertIn(f'ended {conclusion} ("Admit the tag" ended {conclusion})', refused.stderr)

        # Nothing was signed, so there is no draft either: publish says why, and what runs the jobs again.
        rehearse("failure", ("Sign the metadata", "failure"))
        self.state("none")
        self.github_rust_run(self.git("rev-parse", "v0.2.4^{commit}"), passed=True)
        refused = self.release("publish", "0.2.4", "--actions", "--yes")
        self.assertEqual(refused.returncode, 1)
        self.assertIn(f"v0.2.4 is pushed and has no draft yet: {said}", refused.stderr)
        self.assertIn("gh run rerun 77 -R CarsonBurke/cagents", refused.stderr)

        self.state("draft")
        accepted = rehearse("success")
        self.assertEqual(accepted.returncode, 0, accepted.stderr)

    def shippable(self, *, canaries=True):
        """Main has a commit GitHub has built for both platforms and whose tests
        passed; its tag's workflow signs a draft. Returns it and the digest of its metadata."""
        workflow = self.repo / ".github/workflows/release-canary.yml"
        if canaries:
            workflow.parent.mkdir(parents=True)
            workflow.write_text("name: Canary\n")
        website = self.repo / "website/releases.json"
        website.parent.mkdir()
        website.write_text(json.dumps([
            {"tag": "v0.2.4", "date": "2026-12-26", "headline": "It asks before it closes.", "new": ["One thing."]},
        ], indent=2) + "\n")
        sha = self.commit("feat(chat): ask before closing")
        self.git("push", "-q", "origin", "main")
        self.qualified({sha: True})
        draft = self.root / "drafts/v0.2.4"
        draft.mkdir(parents=True)
        (draft / "release-metadata.json").write_text('{"version": "0.2.4"}\n')
        (self.root / "signs").touch()
        return sha, hashlib.sha256((draft / "release-metadata.json").read_bytes()).hexdigest()

    def qualified(self, commits, platforms=("linux", "macos")):
        """GitHub has built `commits`, oldest first, for `platforms`; each maps to whether its tests passed."""
        runs = [self.qualification(100 + idx, sha, platforms) for idx, sha in enumerate(commits)]
        (self.root / "qualified-runs").write_text(json.dumps({"workflow_runs": runs}))
        (self.root / "rust-runs").unlink(missing_ok=True)
        for sha, passed in commits.items():
            if passed is not None:
                self.verdict(sha, passed)

    def canaries(self, digest, run_id=None, linux="passed", mac="passed", source="0.2.3"):
        """What the canaries showed: the result of the workflow's run `run_id`, or a file."""
        path = self.root / (f"canaries-{run_id}.json" if run_id else "canaries.json")
        path.write_text(json.dumps({"version": "0.2.4", "metadata_sha256": digest, "canaries": [
            {"platform": TARGET, "from_version": source, "to_this": linux, "from_this": "not run"},
            {"platform": "aarch64-apple-darwin", "from_version": source if mac != "not run" else "", "to_this": mac, "from_this": "not run"}]}))
        return str(path)

    def publications(self):
        return [line for line in self.log("calls.log") if line.startswith("publish-release")]

    def test_a_dry_run_of_ship_names_the_newest_complete_commit_and_what_it_leaves_out(self):
        self.qualified({self.bump: True, self.feature: True, self.fix: False})
        result = self.release("ship", "--dry-run")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"v0.2.4 would be {self.feature} (feat(chat): something people asked for)\n"
                      f"It is 1 commit(s) and 0 min behind main and leaves out:\n  {self.fix[:7]}", result.stdout)
        self.assertRegex(result.stdout, r"Not taken: \w+ fix\(terminal\): something that broke, as its tests failed\.")
        # Its own release workflow, which signs the notes, doesn't ask main for one.
        self.assertIn("at that commit has no summary of v0.2.4, so", result.stdout)
        # One that lacks its Mac bundle or its tests is no candidate, by name either.
        self.qualified({self.fix: True}, platforms=("linux",))
        lacking = self.release("ship", "--dry-run", "--commit", self.fix)
        self.assertEqual(lacking.returncode, 0, lacking.stderr)
        self.assertIn("its qualification run made no Apple Silicon bundle", lacking.stdout)
        self.assertIn("It still needs:\n  its files, which GitHub is not building yet\nMain's sentinel has not said yet whether it compiles.", lacking.stdout)
        lacking = self.release("ship", "--dry-run", "--commit", self.feature)
        self.assertIn("  its tests, which GitHub has not started\n  its files, which GitHub is not building yet\n", lacking.stdout)
        # What an earlier release left without a bundle has nothing to do with this one.
        released = self.git("rev-parse", "v0.2.3^{commit}")
        self.assertIn("Not taken: ", self.release("ship", "--dry-run").stdout)
        self.qualified({released: True}, platforms=("linux",))
        self.assertNotIn("Not taken: ", self.release("ship", "--dry-run").stdout)
        self.qualified({self.feature: None})
        self.building(self.fix)
        refused = self.release("ship", "--dry-run")
        self.assertIn("GitHub did not test it, since a newer commit came before its turn", refused.stdout)
        self.github_rust_run(self.feature, status="in_progress", conclusion="")
        self.assertIn("its tests have not finished", self.release("ship", "--dry-run", "--commit", self.feature).stdout)
        self.assertRegex(refused.stdout, r"Being built: \w+ fix\(terminal\): something that broke \(its page\)")
        self.assertIn("no commit of main can be released yet, and none is being tested", refused.stderr)
        self.assertFalse(any(line.startswith("workflow run") for line in self.log("gh.log")))
        self.assertEqual(self.git("tag", "--list", "v0.2.4"), "")
        self.assertEqual(self.git("tag", "--list", "v0.2.4", cwd=self.origin), "")

    def test_ship_finds_a_commit_behind_newer_bundles_whose_tests_failed(self):
        broken = [self.fix, *(self.commit(f"fix(terminal): try {n}") for n in range(4))]
        self.git("push", "-q", "origin", "main")
        self.qualified({self.feature: True, **dict.fromkeys(broken, False)})
        result = self.release("ship", "--dry-run")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"v0.2.4 would be {self.feature} ", result.stdout)

    def test_ship_makes_a_nightly_of_a_commit_of_main_and_offers_it_to_nobody(self):
        sha, digest = self.shippable()
        self.canaries(digest, 501)
        self.assertIn("nothing released", self.release("ship", stdin="0.2.3\n").stderr)
        self.assertEqual(self.git("tag", "--list", "v0.2.4", cwd=self.origin), "")
        result = self.release("ship", stdin="0.2.4\n")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("  It asks before it closes.", result.stdout)
        self.assertEqual(self.git("rev-parse", "v0.2.4^{commit}", cwd=self.origin), sha)
        self.assertIn("release-actions admit v0.2.4 public=ssh-ed25519 FIXTURE", self.log("calls.log"))
        [promoted] = self.publications()
        self.assertEqual(promoted, f"publish-release --version 0.2.4 --promote {digest}")
        # The canaries get their machines while GitHub signs.
        asked = self.log("gh.log")
        started = asked.index("workflow run release-canary.yml -R CarsonBurke/cagents --ref main -f version=0.2.4")
        self.assertLess(started, next(idx for idx, line in enumerate(asked) if line.startswith("run list") and "--event push" in line))
        self.assertEqual(sum(line.startswith("workflow run") for line in asked), 1)
        self.assertLess(self.log("calls.log").index(promoted), self.log("calls.log").index(self.landing()))
        self.assertRegex(result.stdout, r"v0\.2\.4 is out as a nightly, \d+ s after ship began\.\n")
        self.assertTrue(result.stdout.endswith("  scripts/release offer 0.2.4\n"), result.stdout)
        # The draft was not rehearsed, and nothing asks for that or talks to fw16.
        self.assertFalse((self.root / "prove.log").exists())
        self.assertNotIn("rehearse", result.stdout)
        self.assertEqual(self.log("ssh.log"), [])

    def building(self, *commits, status="in_progress"):
        """GitHub lists runs that build `commits`."""
        (self.root / "runs").write_text(json.dumps([
            {"status": status, "displayTitle": f"Qualify {sha}", "url": "its page"} for sha in commits]))

    def build(self, run_id, sha, status, conclusion=None, platforms=(), starter="User"):
        """GitHub's run `run_id` builds `sha`, and has kept the files for `platforms`."""
        path = self.root / "qualified-runs"
        runs = [run for run in json.loads(path.read_text())["workflow_runs"] if run["id"] != run_id] if path.exists() else []
        path.write_text(json.dumps({"workflow_runs": runs + [
            self.qualification(run_id, sha, platforms) | {"status": status, "conclusion": conclusion, "display_title": f"Qualify {sha}",
                                                          "triggering_actor": {"type": starter}}]}))

    def rust_tests(self, sha, status, conclusion=None):
        (self.root / "rust-runs").unlink(missing_ok=True)
        self.github_rust_run(sha, status=status, conclusion=conclusion or "")

    def timeline(self, *changes):
        """GitHub shows what the first of `changes` makes of it, and that of the next each time ship has waited."""
        files = ("qualified-*", "run-jobs-*", "rust-runs", "compile-runs", "check-*", "macos-runs")
        shutil.rmtree(self.root / "moments", ignore_errors=True)
        for idx, change in enumerate(changes):
            for made in [change] if callable(change) else change:
                made()
            moment = self.root / "moments" / f"{idx:02}"
            moment.mkdir(parents=True)
            for path in (path for pattern in files for path in self.root.glob(pattern)):
                shutil.copy2(path, moment)
        self.tool(self.bin / "sleep", """#!/bin/bash
next=$(ls -d "$FIXTURE"/moments/* 2>/dev/null | head -n1)
[[ -n $next ]] || { echo "nothing more happens" >> "$FIXTURE/stuck"; (($(wc -l < "$FIXTURE/stuck") < 60)) || kill $PPID; exit 0; }
rm -f "$FIXTURE"/qualified-* "$FIXTURE"/run-jobs-* "$FIXTURE/rust-runs" "$FIXTURE/compile-runs" "$FIXTURE"/check-* "$FIXTURE/macos-runs"
mv "$next"/* "$FIXTURE" && rmdir "$next"
""")
        subprocess.run([self.bin / "sleep"], check=True, env=self.env)

    def dispatched(self):
        return [line for line in self.log("gh.log") if line.startswith("workflow run release.yml")]

    def test_ship_waits_for_the_tests_and_has_github_build_what_nothing_builds(self):
        sha, digest = self.shippable()
        self.canaries(digest, 501)
        (self.root / "qualified-runs").unlink()
        self.timeline(
            (lambda: self.rust_tests(sha, "in_progress"), lambda: self.build(200, sha, "pending", starter="Bot")),
            # Its own run, once asked for, is not listed at once.
            lambda: None,
            (lambda: self.build(200, sha, "completed", "cancelled"), lambda: self.build(201, sha, "queued")),
            lambda: self.build(201, sha, "in_progress"),
            lambda: self.rust_tests(sha, "completed", "success"),
            # GitHub had no Mac for it.
            lambda: self.build(201, sha, "completed", "success", ("linux",)),
            lambda: self.build(202, sha, "in_progress"),
            lambda: self.build(202, sha, "in_progress", platforms=("linux",)),
            lambda: self.build(202, sha, "completed", "success", ("linux", "macos")))
        result = self.release("ship", "--commit", sha, stdin="0.2.4\n")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse((self.root / "stuck").exists())
        self.assertEqual(self.dispatched(), [
            f"workflow run release.yml -R CarsonBurke/cagents --ref main -f commit={sha} -f verify_macos=true"] * 2)
        # The run that waited for others would build the same again.
        self.assertEqual([line for line in self.log("gh.log") if line.startswith("run cancel")][0], "run cancel 200 -R CarsonBurke/cagents")
        runs = "https://github.com/CarsonBurke/cagents/actions/runs"
        said = [line for line in result.stdout.splitlines()
                if line.startswith(("Interrupted", "Started building", "Waiting", "GitHub ", "A build", "Tagged"))]
        self.assertEqual([re.sub(r"\(\d+ s\)$", "(T)", line) for line in said], [
            f"Interrupted, it goes on with: scripts/release ship --commit {sha}",
            "Started building it.",
            f"Waiting for its tests, which are running ({runs}/1001), and its files ({runs}/201).",
            f"Waiting for its files ({runs}/201).",
            f"A build of it got no Mac, broke off or was cancelled: {runs}/201",
            "Started building it.",
            f"Waiting for its files ({runs}/202).",
            f"Waiting for its files for Apple Silicon and updates ({runs}/202).",
            "GitHub has tested and built it (T)",
            "Tagged v0.2.4 (T)"])
        self.assertEqual(self.git("rev-parse", "v0.2.4^{commit}", cwd=self.origin), sha)

    def test_a_build_ship_starts_takes_the_macs_of_automatic_ones(self):
        sha, _ = self.shippable()
        newer = self.commit("fix(chat): something later")
        self.git("push", "-q", "origin", "main")
        (self.root / "qualified-runs").unlink()
        bot = {"triggering_actor": {"type": "Bot"}}

        def others():
            path = self.root / "qualified-runs"
            runs = json.loads(path.read_text())["workflow_runs"] if path.exists() else []
            path.write_text(json.dumps({"workflow_runs": runs + [
                self.qualification(run, commit, ()) | {"status": status, "conclusion": None, "display_title": f"Qualify {commit}"} | starter
                for run, commit, status, starter in (
                    (110, self.bump, "in_progress", bot), (111, self.feature, "in_progress", bot),
                    # A person's, a newer one at work, and one that waits.
                    (112, self.fix, "in_progress", {"triggering_actor": {"type": "User"}}),
                    (113, newer, "in_progress", bot), (114, newer, "pending", bot))]}))
        (self.root / "macos-runs").write_text(json.dumps({"workflow_runs": [
            {"id": run + 100, "status": status, "display_title": f"Apple Silicon {commit} for run {run}", "head_sha": sha} | bot
            for run, status, commit in ((110, "completed", self.bump), (111, "in_progress", self.feature),
                                        (112, "in_progress", self.fix), (113, "in_progress", newer))]}))
        cancelled = lambda: [line.split()[2] for line in self.log("gh.log") if line.startswith("run cancel")]
        named = ("which are cancelled. Another ship may be waiting for one; to release that commit instead, name it:\n"
                 f"  --commit {self.feature} (feat(chat): something people asked for): "
                 "https://github.com/CarsonBurke/cagents/actions/runs/111\n\n")
        self.rust_tests(sha, "in_progress")
        others()
        shown = self.release("ship", "--dry-run", "--commit", sha)
        self.assertTrue(shown.stdout.endswith(named), shown.stdout)
        # Whoever would rather keep it answers no.
        refused = self.release("ship", "--commit", sha, stdin="\n")
        self.assertIn("nothing released", refused.stderr)
        self.assertIn(named, refused.stdout)
        self.assertEqual((cancelled(), self.dispatched()), ([], []))
        # One that is being built already takes no other's Macs.
        self.build(120, sha, "in_progress", starter="Bot")
        self.assertNotIn("which are cancelled", self.release("ship", "--dry-run", "--commit", sha).stdout)

        (self.root / "qualified-runs").unlink()
        self.timeline((lambda: self.rust_tests(sha, "in_progress"), others),
                      lambda: self.build(201, sha, "in_progress"),
                      lambda: self.rust_tests(sha, "completed", "failure"))
        result = self.release("ship", "--yes", "--commit", sha)
        self.assertIn("as its tests failed", result.stderr)
        self.assertIn(named, result.stdout)
        self.assertEqual(cancelled(), ["114", "111", "211"])
        self.assertRegex(result.stdout, r"Cancelled the build of \w+ feat\(chat\): something people asked for, "
                                        r"which would hold the Macs it needs: https://\S+/runs/111\n")

    def test_ship_cancels_no_build_at_work_that_it_did_not_name(self):
        sha, _ = self.shippable()
        (self.root / "qualified-runs").write_text('{"workflow_runs": []}')
        # Its own build got no Mac, and an automatic one has started since the question.
        self.timeline((lambda: self.rust_tests(sha, "in_progress"), lambda: self.build(201, sha, "in_progress")),
                      (lambda: self.build(201, sha, "completed", "cancelled"),
                       lambda: self.build(210, self.feature, "in_progress", starter="Bot")),
                      lambda: self.build(202, sha, "in_progress"),
                      lambda: self.rust_tests(sha, "completed", "failure"))
        result = self.release("ship", "--yes", "--commit", sha)
        self.assertIn("as its tests failed", result.stderr)
        self.assertEqual(len(self.dispatched()), 1)
        self.assertFalse(any(line.startswith("run cancel") for line in self.log("gh.log")))

    def test_ship_waits_for_a_build_somebody_else_started_of_its_commit(self):
        sha, _ = self.shippable()
        (self.root / "qualified-runs").write_text('{"workflow_runs": []}')
        # An automatic run of it waits too, and loses its turn to nobody's harm.
        self.timeline((lambda: self.rust_tests(sha, "in_progress"), lambda: self.build(200, sha, "pending"),
                       lambda: self.build(201, sha, "pending", starter="Bot")),
                      lambda: None,
                      lambda: self.rust_tests(sha, "completed", "failure"))
        result = self.release("ship", "--yes", "--commit", sha)
        self.assertIn("as its tests failed", result.stderr)
        self.assertIn("its files, whose build waits for its turn (https://github.com/CarsonBurke/cagents/actions/runs/200)", result.stdout)
        self.assertEqual(self.dispatched(), [])
        self.assertFalse(any(line.startswith("run cancel") for line in self.log("gh.log")))

    def test_ship_stops_at_what_waiting_cannot_change(self):
        sha, _ = self.shippable()
        running = lambda: self.build(201, sha, "in_progress")
        for case, said, *moments in (
            ("tests failed", "as its tests failed or could not run: https://github.com/CarsonBurke/cagents/actions/runs/1001",
             lambda: self.rust_tests(sha, "in_progress"), lambda: self.rust_tests(sha, "completed", "failure")),
            ("build failed", "GitHub could not build",
             lambda: self.rust_tests(sha, "in_progress"), lambda: self.build(201, sha, "completed", "failure", ("linux",))),
            ("a newer commit was tested instead", "a newer commit of main came before its turn",
             lambda: self.rust_tests(sha, "pending"), *[lambda: self.rust_tests(sha, "completed", "cancelled")] * 4),
        ):
            with self.subTest(case):
                (self.root / "qualified-runs").unlink(missing_ok=True)
                self.timeline((running, moments[0]), *moments[1:])
                refused = self.release("ship", "--yes", "--commit", sha)
                self.assertEqual(refused.returncode, 1)
                self.assertIn(said, refused.stderr)
                # Run again, it finds the same.
                again = self.release("ship", "--dry-run", "--commit", sha)
                self.assertEqual("still needs" in again.stdout, case.startswith("a newer"))
        with self.subTest("no Mac, ever"):
            (self.root / "qualified-runs").write_text('{"workflow_runs": []}')
            self.timeline(lambda: self.rust_tests(sha, "completed", "success"), *[
                (lambda run=run: self.build(run, sha, "completed", "success", ("linux",))) for run in range(202, 206)])
            refused = self.release("ship", "--yes", "--commit", sha)
            self.assertIn(f"3 builds of {sha} got no Mac, broke off or were cancelled", refused.stderr)
            self.assertEqual(len(self.dispatched()), 3)
        self.assertEqual(self.git("tag", "--list", "v0.2.4", cwd=self.origin), "")

    def compiling(self, sha, *steps, conclusion=None):
        """GitHub compiles `sha`: one lane is at work, and the other ended these steps, by name and conclusion."""
        page = "https://github.com/CarsonBurke/cagents/actions/runs/800"
        (self.root / "compile-runs").write_text(json.dumps({"workflow_runs": [
            {"id": 800, "head_branch": "main", "head_sha": sha, "event": "push", "html_url": page,
             "status": "completed" if conclusion else "in_progress", "conclusion": conclusion}]}))
        (self.root / "run-jobs-800").write_text(json.dumps({"jobs": [
            {"name": "Compile ui", "html_url": f"{page}/job/1", "steps": []},
            {"name": "Compile host", "html_url": f"{page}/job/2",
             "steps": [{"name": name, "conclusion": ended} for name, ended in steps]}]}))

    def test_ship_stops_as_soon_as_a_lane_failed_while_others_go_on(self):
        sha, _ = self.shippable()
        with self.subTest("a lint error"):
            (self.root / "qualified-runs").write_text('{"workflow_runs": []}')
            (self.root / "rust-runs").unlink(missing_ok=True)
            (self.root / "macos-runs").write_text(json.dumps({"workflow_runs": [
                {"id": 301, "status": "in_progress", "display_title": f"Apple Silicon {sha} for run 201", "head_sha": sha}]}))
            self.timeline(lambda: self.compiling(sha), lambda: self.build(201, sha, "in_progress"),
                          # Losing a cache is no failure.
                          lambda: self.compiling(sha, ("Start from main's build output", "failure")),
                          lambda: self.compiling(sha, ("Check and lint every target", "failure")))
            refused = self.release("ship", "--yes", "--commit", sha)
            self.assertFalse((self.root / "stuck").exists())
            self.assertIn(f"{sha} cannot be released, as it does not compile or has a lint error: "
                          "https://github.com/CarsonBurke/cagents/actions/runs/800/job/2.", refused.stderr)
            self.assertIn("Waiting for its tests, which have not started while it compiles, and never do if a newer commit takes its turn (", refused.stdout)
            # Its files are of no use then.
            self.assertEqual([line.split()[2] for line in self.log("gh.log") if line.startswith("run cancel")], ["201", "301"])
            # Once the run ended, it is no different, though the lanes that compile are tested.
            self.compiling(sha, ("Check and lint every target", "failure"), conclusion="failure")
            self.rust_tests(sha, "in_progress")
            self.assertIn("does not compile", self.release("ship", "--yes", "--commit", sha).stderr)
            self.build(201, sha, "completed", "success", ("linux", "macos"))
            passed_over = self.release("ship", "--dry-run")
            self.assertIn("as it does not compile or has a lint error.", passed_over.stdout)
        with self.subTest("a compile check that failed at something else"):
            (self.root / "gh.log").unlink()
            (self.root / "rust-runs").unlink()
            self.compiling(sha, ("Download crates", "failure"), conclusion="failure")
            self.assertIn("as its tests failed or could not run.", self.release("ship", "--dry-run").stdout)
            (self.root / "qualified-runs").write_text('{"workflow_runs": []}')
            self.timeline(lambda: self.compiling(sha), lambda: self.build(201, sha, "in_progress"),
                          lambda: self.compiling(sha, ("Download crates", "failure"), conclusion="failure"))
            refused = self.release("ship", "--yes", "--commit", sha)
            self.assertIn("as its tests failed or could not run: https://github.com/CarsonBurke/cagents/actions/runs/800.", refused.stderr)
            self.assertIn("If that was only by chance, have GitHub run them again", refused.stderr)
            # Its files are good once that is run again.
            self.assertFalse(any(line.startswith("run cancel") for line in self.log("gh.log")))
        with self.subTest("a failed test"):
            (self.root / "gh.log").unlink()
            (self.root / "compile-runs").unlink()

            def testing(*steps):
                self.rust_tests(sha, "in_progress")
                (self.root / "run-jobs-1001").write_text(json.dumps({"jobs": [
                    {"name": "Rust host", "html_url": "https://github.com/its-job",
                     "steps": [{"name": name, "conclusion": ended} for name, ended in steps]}]}))
            self.timeline(testing, lambda: testing(("Build and lint", "success"), ("Test", "failure")))
            refused = self.release("ship", "--yes", "--commit", sha)
            self.assertIn("as its tests failed or could not run: https://github.com/its-job. Release a commit with the repair.", refused.stderr)
            # They can have failed by chance, and its files are good then.
            self.assertFalse(any(line.startswith("run cancel") for line in self.log("gh.log")))
        self.assertEqual(self.git("tag", "--list", "v0.2.4", cwd=self.origin), "")

    def checked(self, sha, state, text="Compiles as it ships"):
        """main's sentinel wrote what it found of `sha`."""
        (self.root / f"check-{sha}").write_text(json.dumps({"statuses": [
            {"context": "cagents/fw16-tests", "state": "success", "target_url": None, "description": "Another check"},
            {"context": "cagents/main-build", "state": state, "description": text,
             "target_url": "https://github.com/the-issue" if state == "failure" else None}]}))

    ERROR = "macos-ui: error[E0433]: failed to resolve: use of undeclared type `Ordering`"

    def test_ship_stops_at_what_mains_sentinel_found(self):
        sha, _ = self.shippable()
        refusal = (f"as main's sentinel found that it does not compile or has a lint error ({self.ERROR}): "
                   "https://github.com/the-issue. Release a commit with the repair")
        cancelled = lambda: [line.split()[2] for line in self.log("gh.log") if line.startswith("run cancel")]
        (self.root / "qualified-runs").write_text('{"workflow_runs": []}')
        testing = lambda: self.rust_tests(sha, "in_progress")
        with self.subTest("an answer while it waits"):
            (self.root / "macos-runs").write_text(json.dumps({"workflow_runs": [
                {"id": 301, "status": "in_progress", "display_title": f"Apple Silicon {sha} for run 201", "head_sha": sha}]}))
            self.timeline(testing, lambda: self.build(201, sha, "in_progress"), lambda: None,
                          lambda: self.checked(sha, "failure", self.ERROR))
            refused = self.release("ship", "--yes", "--commit", sha)
            self.assertFalse((self.root / "stuck").exists())
            self.assertIn(f"{sha} cannot be released, {refusal}", refused.stderr)
            # Said once, and waited for by nothing.
            self.assertEqual(refused.stdout.count("sentinel has not said yet whether it compiles"), 1)
            self.assertEqual(len(self.dispatched()), 1)
            self.assertEqual(cancelled(), ["201", "301"])
        with self.subTest("an answer from before"):
            (self.root / "gh.log").unlink()
            for how in ("--yes", "--dry-run"):
                self.assertIn(refusal, self.release("ship", how, "--commit", sha).stderr)
            self.assertEqual(self.dispatched(), [])
            # Of its own accord it takes another.
            self.rust_tests(self.fix, "in_progress")
            self.github_rust_run(sha, status="in_progress", conclusion="")
            other = self.release("ship", "--dry-run")
            self.assertIn(f"v0.2.4 would be {self.fix}", other.stdout)
            self.assertIn(f"feat(chat): ask before closing, as it does not compile or has a lint error ({self.ERROR}).", other.stderr)
        with self.subTest("a build that is complete has proved it"):
            self.qualified({sha: True})
            self.assertIn(f"v0.2.4 would be {sha}", self.release("ship", "--dry-run").stdout)

    def test_ship_takes_the_sentinels_answer_for_what_rust_does_not_read(self):
        code, _ = self.shippable()
        (self.repo / "docs").mkdir(exist_ok=True)
        (self.repo / "docs/notes.md").write_text("Notes.\n")
        noted = self.commit("docs: only words")
        self.git("push", "-q", "origin", "main")
        (self.root / "qualified-runs").write_text('{"workflow_runs": []}')
        self.rust_tests(code, "in_progress")
        ship = lambda: self.release("ship", "--dry-run", "--commit", noted)
        self.assertIn("sentinel has not said yet whether it compiles", ship().stdout)
        self.checked(code, "failure", self.ERROR)
        self.assertIn(f"{noted} cannot be released, as main's sentinel found", ship().stderr)
        self.checked(code, "success")
        passed = ship()
        self.assertEqual(passed.returncode, 0, passed.stderr)
        self.assertNotIn("sentinel", passed.stdout)
        # One that changes code may have the repair, so that is only said.
        (self.root / f"check-{code}").unlink()
        self.checked(self.fix, "failure", self.ERROR)
        suspect = ship()
        self.assertEqual(suspect.returncode, 0, suspect.stderr)
        self.assertIn(f"the last commit before it that main's sentinel checked, does not ({self.ERROR}): https://github.com/the-issue.", suspect.stdout)
        # Another commit's answer that it compiles says nothing of this one.
        self.checked(self.fix, "success")
        self.assertIn("sentinel has not said yet whether it compiles", ship().stdout)
        # Nor does a GitHub that does not answer hold a release up.
        (self.root / "checks-fail").touch()
        unread = ship()
        self.assertEqual(unread.returncode, 0, unread.stderr)
        self.assertIn("sentinel has not said yet whether it compiles", unread.stdout)

    def test_ship_stops_as_soon_as_a_mac_could_not_compile_it(self):
        sha, _ = self.shippable()
        (self.root / "qualified-runs").write_text('{"workflow_runs": []}')
        page = "https://github.com/CarsonBurke/cagents/actions/runs/301/job/1"

        def macs(status, *steps):
            (self.root / "macos-runs").write_text(json.dumps({"workflow_runs": [
                {"id": 301, "status": status, "display_title": f"Apple Silicon {sha} for run 201", "head_sha": sha,
                 "path": ".github/workflows/release-macos.yml", "event": "workflow_dispatch", "head_branch": "main",
                 "repository": {"id": 94}, "head_repository": {"id": 94}}]}))
            (self.root / "run-jobs-301").write_text(json.dumps({"jobs": [
                {"name": "core on macos-15", "conclusion": None, "html_url": f"{page}0", "steps": []},
                {"name": "ui on macos-26", "conclusion": "failure", "html_url": page,
                 "steps": [{"name": name, "conclusion": ended} for name, ended in steps]}]}))
        part = "Build the part, and package the release if the other one is there"
        broken = "The code does not compile for Apple Silicon"
        self.timeline((lambda: self.rust_tests(sha, "in_progress"), lambda: self.build(201, sha, "in_progress", starter="Bot"),
                       lambda: macs("in_progress", (part, "failure"), (broken, "skipped"))),
                      lambda: None,
                      lambda: macs("in_progress", (part, "failure"), (broken, "success")))
        refused = self.release("ship", "--yes", "--commit", sha)
        self.assertFalse((self.root / "stuck").exists())
        self.assertIn("Waiting for its tests", refused.stdout)
        self.assertIn(f"{sha} cannot be released, as it does not compile for Apple Silicon: {page}.", refused.stderr)
        # Its other Mac stops. The run that waits for them is left to fail, as one cancelled would be built again.
        self.assertEqual([line.split()[2] for line in self.log("gh.log") if line.startswith("run cancel")], ["301"])
        self.build(201, sha, "completed", "failure", starter="Bot")
        macs("completed", (part, "failure"), (broken, "success"))
        again = self.release("ship", "--yes", "--commit", sha).stderr
        self.assertIn(f"does not compile for Apple Silicon: {page}.", again)
        self.assertIn(f"If the cause is not in the code, start another build, then run ship again: gh workflow run release.yml "
                      f"-R CarsonBurke/cagents --ref main -f commit={sha}", again)
        self.assertEqual(self.dispatched(), [])

        def progress():
            shown = subprocess.run([self.repo / "scripts/release-actions", "build-progress", sha], cwd=self.repo, text=True,
                                   capture_output=True, env=self.env | {"CAGENTS_RELEASE_GITHUB_REPOSITORY": "CarsonBurke/cagents"})
            return shown.stdout.rstrip("\n").split("\t")
        # An older run that still goes on, or waits, would end the same. One that is complete has the files.
        for status in ("in_progress", "pending"):
            self.build(150, sha, status)
            self.assertEqual(progress(), ["failed", "201", page])
        self.build(150, sha, "completed", "success", ("linux", "macos"))
        self.assertEqual(progress(), ["complete", "150", "1"])

    def test_ship_does_not_build_a_commit_whose_tests_were_cancelled_at_work(self):
        sha, _ = self.shippable()
        page = "https://github.com/CarsonBurke/cagents/actions/runs/1001"
        lost = {"name": "Rust ui", "conclusion": "cancelled", "html_url": f"{page}/job/1",
                "steps": [{"name": "Build and lint", "conclusion": None}, {"name": "Test", "conclusion": None}]}
        passed = {"name": "Rust host", "conclusion": "success", "html_url": f"{page}/job/2",
                  "steps": [{"name": "Build and lint", "conclusion": "success"}, {"name": "Test", "conclusion": "success"}]}
        failed = passed | {"conclusion": "failure", "steps": [
            {"name": "Build and lint", "conclusion": "success"}, {"name": "Test", "conclusion": "failure"}]}

        def cancelled(other):
            self.rust_tests(sha, "completed", "cancelled")
            (self.root / "run-jobs-1001").write_text(json.dumps({"jobs": [lost, other]}))
        build_ends = lambda: self.build(201, sha, "completed", "cancelled", starter="Bot")
        for case, other, where, waiting in (
            ("a lost machine, and ship was waiting", passed, page, True),
            ("a lost machine", passed, page, False),
            ("a lost machine and a lane that failed", failed, f"{page}/job/2", False),
        ):
            for at_once in (True, False):
                with self.subTest(case, build_ends_with_it=at_once):
                    (self.root / "qualified-runs").unlink(missing_ok=True)
                    going = lambda: (self.rust_tests(sha, "in_progress"), self.build(201, sha, "in_progress", starter="Bot"))
                    end = lambda: (cancelled(other), build_ends() if at_once else None)
                    self.timeline(*([going] if waiting else [(going, end)]), *([end] if waiting else []), build_ends)
                    refused = self.release("ship", "--yes", "--commit", sha)
                    self.assertEqual(refused.returncode, 1)
                    self.assertIn(f"as its tests failed or could not run: {where}. Release a commit with the repair.", refused.stderr)
                    self.assertEqual(self.dispatched(), [])
        with self.subTest("a commit passed over"):
            shutil.rmtree(self.root / "moments", ignore_errors=True)
            self.build(201, sha, "completed", "success", ("linux", "macos"))
            for other in (passed, failed):
                cancelled(other)
                self.assertIn("as its tests failed or could not run.", self.release("ship", "--dry-run").stdout)
            # A newer commit took its turn before any lane began.
            (self.root / "run-jobs-1001").write_text('{"jobs": []}')
            self.assertIn("as GitHub did not test it, since a newer commit came before its turn.", self.release("ship", "--dry-run").stdout)
            # Without its jobs it can't be told which it was.
            (self.root / "run-jobs-1001").unlink()
            self.assertIn("as its tests have not finished.", self.release("ship", "--dry-run").stdout)
        self.assertEqual(self.git("tag", "--list", "v0.2.4", cwd=self.origin), "")

    def test_ship_starts_nothing_for_a_version_released_meanwhile(self):
        sha, _ = self.shippable()
        (self.root / "qualified-runs").write_text('{"workflow_runs": []}')

        self.timeline(lambda: self.build(201, sha, "in_progress"), lambda: None)
        # Another computer's ship tags while this one looks away.
        sleep = (self.bin / "sleep").read_text()
        self.tool(self.bin / "sleep", sleep.replace("#!/bin/bash\n", f"""#!/bin/bash
git -C {self.repo} push -q origin {self.fix}:refs/tags/v0.2.4 2>/dev/null
jq '.workflow_runs[0] += {{status: "completed", conclusion: "cancelled"}}' "$FIXTURE"/moments/*/qualified-runs > "$FIXTURE/next" 2>/dev/null \\
    && for moment in "$FIXTURE"/moments/*; do cp "$FIXTURE/next" "$moment/qualified-runs"; done
""", 1))
        refused = self.release("ship", "--yes", "--commit", sha)
        self.assertIn(f"v0.2.4 was released meanwhile, from {self.fix}; to go on with that: scripts/release ship", refused.stderr)
        self.assertEqual(self.dispatched(), [])

    def test_ship_does_not_build_what_mains_release_workflow_no_longer_can(self):
        old, _ = self.shippable()
        workflow = self.repo / ".github/workflows/release-macos.yml"
        workflow.write_text("name: changed\n")
        self.commit("build(release): change how Macs build")
        self.git("push", "-q", "origin", "main")
        (self.root / "qualified-runs").write_text('{"workflow_runs": []}')
        refused = self.release("ship", "--yes", "--commit", old)
        self.assertIn(f"main's release workflow has changed since {old}", refused.stderr)
        self.assertEqual(self.dispatched(), [])

    def test_ship_waits_for_the_commit_that_is_likely_ready_first(self):
        (self.root / "qualified-runs").write_text('{"workflow_runs": []}')
        docs = self.repo / "docs"
        docs.mkdir()
        (docs / "notes.md").write_text("Notes.\n")
        noted = self.commit("docs: what only GitHub's tests leave out")
        self.git("push", "-q", "origin", "main")

        def chosen(tests, *built, status="in_progress"):
            (self.root / "rust-runs").unlink(missing_ok=True)
            for sha, (now, conclusion) in tests.items():
                self.github_rust_run(sha, status=now, conclusion=conclusion)
            self.building(*built, status=status)
            result = self.release("ship", "--dry-run")
            found = re.search(r"v0\.2\.4 would be (\w+)", result.stdout)
            return found and found[1]

        passed, testing, waiting, failed = (("completed", "success"), ("in_progress", ""), ("pending", ""),
                                            ("completed", "failure"))
        self.assertEqual(chosen({self.feature: passed, self.fix: testing}, self.feature, self.fix), self.feature)
        self.assertEqual(chosen({self.feature: passed, self.fix: testing}, self.fix), self.fix)
        self.assertEqual(chosen({self.feature: passed, self.fix: testing}), self.feature)
        # One whose build failed never gets ready.
        self.build(300, self.feature, "completed", "failure")
        self.assertEqual(chosen({self.feature: passed, self.fix: testing}), noted)
        (self.root / "qualified-runs").write_text('{"workflow_runs": []}')
        # A build that waits for its turn is as good as none.
        self.assertEqual(chosen({self.feature: passed, self.fix: testing}, self.fix, status="pending"), self.feature)
        # One that changes no code has the verdict of the one before it.
        self.assertEqual(chosen({self.fix: passed}), noted)
        self.assertIsNone(chosen({self.feature: failed, self.fix: waiting}, self.feature, self.fix))

    def test_ship_takes_the_newest_commit_whose_update_was_rehearsed(self):
        self.tool(self.repo / "scripts/release-rehearsal", """#!/bin/bash
echo "$*" >> "$FIXTURE/rehearsal.log"
[[ $1 == standings ]] || exit 0
[[ -e $FIXTURE/standings ]] || { echo "HTTP 502" >&2; exit 2; }
cat "$FIXTURE/standings"
""")
        later = self.commit("feat(chat): something later")
        self.git("push", "-q", "origin", "main")
        self.qualified({self.feature: True, self.fix: True, later: True})

        def ship(*arguments, **standings):
            (self.root / "standings").write_text("".join(
                f"{sha}\t{standing}\t{why}\n" for sha, (standing, why) in
                zip((self.feature, self.fix, later), standings.values())))
            result = self.release("ship", "--dry-run", *arguments)
            chosen = re.search(r"v0\.2\.4 would be ([0-9a-f]{40})", result.stdout)
            return chosen and chosen[1], result

        passed, none = ("passed", "updates to it passed"), ("none", "nobody has rehearsed it")
        failed = ("failed", "its rehearsal failed: 0.2.4 from 0.2.3")
        chosen, result = ship(first=passed, second=failed, third=none)
        self.assertEqual(chosen, self.feature, result.stderr)
        self.assertRegex(result.stdout, r"It is 2 commit\(s\) and \d+ min behind main and leaves out:\n"
                                        rf"  {later[:7]}\w* .*\n  {self.fix[:7]}\w* ")
        self.assertRegex(result.stdout, r"Not taken: \w+ feat\(chat\): something later, as nobody has rehearsed it "
                                        rf"\(--commit {later} has that done first\)\.\n")
        self.assertIn("something that broke, as its rehearsal failed: 0.2.4 from 0.2.3.\n", result.stdout)
        self.assertEqual(ship(first=passed, second=passed, third=failed)[0], self.fix)
        # None passed: the newest that may still.
        self.assertEqual(ship(first=none, second=none, third=failed)[0], self.fix)
        self.assertEqual(ship(first=failed, second=("unknown", "it fell silent"), third=failed)[0], self.fix)
        # One whose rehearsal gave up needs somebody to look, so an older one that nobody rehearsed yet comes first.
        gave_up = ("unknown", "it can't be told whether the update works")
        self.assertEqual(ship(first=none, second=gave_up, third=gave_up)[0], self.feature)
        self.assertEqual(ship(first=passed, second=none, third=gave_up)[0], self.feature)
        # A complete commit is no candidate for later either once that failed.
        chosen, result = ship(first=failed, second=failed, third=failed)
        self.assertNotIn(chosen, (self.feature, self.fix, later))
        self.assertEqual(result.stdout.count("as its rehearsal failed"), 3)
        # A person's choice is theirs, and `require` still decides over it.
        (self.root / "rehearsal.log").unlink()
        self.assertEqual(ship("--commit", self.fix, first=passed, second=failed, third=none)[0], self.fix)
        self.assertEqual(self.log("rehearsal.log"), [])
        (self.root / "standings").unlink()
        self.assertIn("cannot read which updates were rehearsed", self.release("ship", "--dry-run").stderr)

    def test_ship_tags_only_an_update_that_was_rehearsed(self):
        # Answers with the next line of "verdicts", as "STATUS REASON".
        self.tool(self.repo / "scripts/release-rehearsal", """#!/bin/bash
[[ $1 != standings ]] || { printf '%s\\tnone\\tnobody has rehearsed it\\n' "${@:2}"; exit 0; }
echo "$*" >> "$FIXTURE/rehearsal.log"
if [[ $1 == ask ]]; then
    [[ ! -e $FIXTURE/ask-refuses ]] || { echo "fw16 cannot be reached" >&2; exit 1; }
    exit 0
elif [[ $1 == ready ]]; then
    [[ ! -e $FIXTURE/not-ready ]] || { echo "the timer isn't running on fw16" >&2; exit 2; }
    exit 0
fi
read -r status reason < "$FIXTURE/verdicts"
sed -i 1d "$FIXTURE/verdicts"
((status == 0)) || exec >&2
echo "$reason"
exit "$status"
""")
        sha, digest = self.shippable()
        self.canaries(digest, 501)
        archive = "a" * 64
        (self.root / "complete-metadata.json").write_text(json.dumps(
            {"assets": {f"cagents-0.2.4-{TARGET}.tar.gz": {"size": 1, "sha256": archive}}}))
        require = f"require {sha} --bundle {archive}"
        (self.root / f"drafts/v0.2.4/cagents-0.2.4-{TARGET}.tar.gz").write_bytes(b"the draft")

        def ship(*verdicts):
            (self.root / "verdicts").write_text("".join(f"{line}\n" for line in verdicts))
            (self.root / "rehearsal.log").unlink(missing_ok=True)
            result = self.release("ship", "--yes")
            asked = self.log("rehearsal.log")
            # Once, before anything else.
            self.assertEqual((asked[0], asked.count(asked[0])), (f"ready {sha}", 1))
            return result, asked[1:]

        (self.root / "not-ready").touch()
        refused, asked = ship()
        self.assertIn("the timer isn't running on fw16", refused.stderr)
        self.assertIn(f"the update to {sha} cannot be rehearsed, and v0.2.4 is not released without that", refused.stderr)
        self.assertNotIn("Interrupted, it goes on with", refused.stdout)
        self.assertEqual(asked, [])
        (self.root / "not-ready").unlink()
        refused, asked = ship("1 the draft was gone after the restart")
        self.assertIn("rehearsing the update to", refused.stderr)
        self.assertIn("failed: the draft was gone after the restart", refused.stderr)
        self.assertEqual(asked, [require])
        (self.root / "ask-refuses").touch()
        refused, asked = ship("3 nobody has rehearsed it")
        self.assertIn("fw16 cannot be reached", refused.stderr)
        ask = f"ask {sha} --bundle {archive}"
        self.assertEqual(asked, [require, ask])
        (self.root / "ask-refuses").unlink()
        refused, _ = ship(*["2 HTTP 502"] * 12)
        self.assertIn("cannot tell whether the update to", refused.stderr)
        refused, asked = ship(*["3 its rehearsal is going on"] * 181)
        self.assertIn("its rehearsal is going on. Look at `journalctl --user -u cagents-release-rehearsal` on fw16", refused.stderr)
        self.assertEqual((len(asked), asked.count(ask)), (182, 1))
        # The rehearsal it asked for has begun once `going on` follows, and has ended when that is over.
        going_on, another = "3 its rehearsal is going on", f"3 another bundle of it was rehearsed, {'d' * 64}"
        for verdicts in ([another, another, going_on, going_on, another], [going_on, another, another, going_on, another]):
            refused, asked = ship(*verdicts)
            self.assertIn(f"has ended without a verdict on the Linux archive {archive}: another bundle", refused.stderr)
            self.assertEqual((len(asked), asked.count(ask)), (len(verdicts) + 1, 1))
        self.assertEqual(self.git("tag", "--list", "v0.2.4", cwd=self.origin), "")
        result, asked = ship("2 HTTP 502", "3 nobody has rehearsed it", "3 its rehearsal is going on",
                             "3 its rehearsal is going on", "0 updates to it passed: 0.2.4 from 0.2.3 abc; untimed 436 ms; failed once: app_tabs", "0")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(re.findall(r"The update to it was rehearsed(.*) \(", result.stdout), [
            "; one wait took 436 ms, which is too long, but others' work on the build host can explain it; failed once: app_tabs", ""])
        # The last is for the draft's own archive, just before that is published.
        drafted = f"require {sha} --bundle {hashlib.sha256(b'the draft').hexdigest()}"
        self.assertEqual(asked, [require, require, ask, require, require, require, drafted])
        self.assertEqual(result.stdout.count("Waiting for the rehearsal of the update: its rehearsal is going on.\n"), 1)
        self.assertEqual(self.git("rev-parse", "v0.2.4^{commit}", cwd=self.origin), sha)

    def test_ship_publishes_no_draft_whose_update_was_not_rehearsed(self):
        self.tool(self.repo / "scripts/release-rehearsal", """#!/bin/bash
echo "$*" >> "$FIXTURE/rehearsal.log"
[[ $1 != ready || ! -e $FIXTURE/not-ready ]] || exit 2
[[ $1 == require ]] || exit 0
read -r status reason < "$FIXTURE/verdicts"
sed -i 1d "$FIXTURE/verdicts"
((status == 0)) || exec >&2
echo "$reason"
exit "$status"
""")
        sha, _ = self.shippable()
        # Pushed by hand, so nothing looked for a verdict before.
        self.git("tag", "-a", "v0.2.4", "-m", "v0.2.4", sha)
        self.git("push", "-q", "origin", "v0.2.4")
        self.state("draft")
        (self.root / "not-ready").touch()
        refused = self.release("ship")
        self.assertIn("v0.2.4 is not released without that", refused.stderr)
        self.assertEqual(self.log("rehearsal.log"), [f"ready {sha}"])
        (self.root / "not-ready").unlink()
        refused = self.release("ship")
        self.assertIn("cannot read the digest of the Linux archive in the draft of v0.2.4", refused.stderr)
        (self.root / "rehearsal.log").unlink()
        # GitHub lists the Mac's files before it.
        (self.root / "drafts/v0.2.4/cagents-0.2.4-aarch64-apple-darwin.tar.gz").write_bytes(b"for a Mac")
        (self.root / f"drafts/v0.2.4/cagents-0.2.4-{TARGET}.tar.gz").write_bytes(b"the draft")
        (self.root / "verdicts").write_text("1 the draft was gone after the restart\n")
        refused = self.release("ship")
        self.assertIn("failed: the draft was gone after the restart. Give v0.2.4 up, and ship releases the next version: "
                      "scripts/release abandon 0.2.4 --reason TEXT", refused.stderr)
        required = f"{sha} --bundle {hashlib.sha256(b'the draft').hexdigest()}"
        self.assertEqual(self.log("rehearsal.log"), [f"ready {sha}", f"require {required}"])
        # The commit qualified again since, and only that bundle was rehearsed.
        another = "3 another bundle of it was rehearsed\n"
        (self.root / "verdicts").write_text(f"{another}3 its rehearsal is going on\n{another}")
        refused = self.release("ship")
        self.assertIn("v0.2.4 is not released, as the rehearsal it asked for has ended without a verdict", refused.stderr)
        self.assertEqual(self.log("rehearsal.log").count(f"ask {required}"), 1)
        self.assertEqual(self.publications(), [])

    def test_ship_goes_on_from_where_the_release_stands(self):
        sha, digest = self.shippable()
        self.git("tag", "-a", "v0.2.4", "-m", "v0.2.4", sha)
        self.git("push", "-q", "origin", "v0.2.4")
        self.git("tag", "-d", "v0.2.4")
        self.assertIn(f"v0.2.4 is on its way, from {sha}", self.release("ship", "--commit", self.fix).stderr)
        self.assertEqual(self.release("ship", "--dry-run").stdout, "v0.2.4 is tagged, and not signed yet.\n")
        # The canaries of an earlier ship have passed since: they are not run again.
        self.state("prerelease")
        self.canaries(digest, 400)
        (self.root / "canary-runs").write_text(json.dumps([{
            "databaseId": 400, "attempt": 1, "status": "in_progress", "displayTitle": "Canary 0.2.4", "url": "fixture"}]))
        result = self.release("ship")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.publications(), [])
        self.assertFalse(any(line.startswith("workflow run") for line in self.log("gh.log")))
        # Offered, with main's next version still to come: only that is left.
        self.state("published")
        result = self.release("ship")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("nightly", result.stdout)
        self.assertEqual(self.publications(), [])
        self.assertEqual(sum(line.startswith("land-pr") for line in self.log("calls.log")), 2)

    def test_ship_runs_a_failed_workflow_again_once(self):
        self.shippable()
        (self.root / "signs").unlink()
        run = {"databaseId": 7, "attempt": 1, "status": "completed", "conclusion": "failure", "displayTitle": "Release",
               "url": "https://github.com/CarsonBurke/cagents/actions/runs/7"}
        (self.root / "runs").write_text(json.dumps([run]))
        (self.root / "rerun-runs").write_text(json.dumps([run | {"attempt": 2}]))
        (self.root / "run-jobs-7").write_text('{"jobs": []}')
        artifacts = self.root / "qualified-artifacts-7"
        artifacts.write_text('{"artifacts": []}')
        refused = self.release("ship", "--yes")
        self.assertEqual(refused.returncode, 1)
        self.assertIn("ended failure", refused.stderr)
        self.assertIn("If publishing refused a draft of other notes, delete that unpublished draft on GitHub and run ship again. ", refused.stderr)
        self.assertIn("scripts/release abandon 0.2.4 --reason TEXT", refused.stderr)
        reruns = lambda: [line for line in self.log("gh.log") if line.startswith("run rerun")]
        self.assertEqual(reruns(), ["run rerun 7 -R CarsonBurke/cagents"])
        # Once it has signed, its notes stay what they were, unless what it
        # signed is gone, or the bundle it signed (1003) is and there is another.
        for attempt, signed, expired in ((3, 2000, False), (4, 2000, True), (5, 900, False)):
            artifacts.write_text(json.dumps({"artifacts": [
                {"id": signed - 1, "name": "unsigned-metadata-2", "expired": False},
                {"id": signed, "name": "signed-release-2", "expired": expired}]}))
            (self.root / "rerun-runs").write_text(json.dumps([run | {"attempt": attempt}]))
            self.assertEqual(self.release("ship", "--yes").returncode, 1)
        self.assertEqual(reruns()[1:], ["run rerun 7 --failed -R CarsonBurke/cagents"] + ["run rerun 7 -R CarsonBurke/cagents"] * 2)
        # Without any, publishing can only fail again.
        kept = self.root / "qualified-artifacts-100"
        kept.write_text(kept.read_text().replace('"expired": false', '"expired": true'))
        refused = self.release("ship", "--yes")
        self.assertEqual(refused.returncode, 1)
        self.assertIn("has no complete bundle", refused.stderr)
        self.assertEqual(len(reruns()), 4)
        self.assertEqual(self.publications(), [])

    def test_a_canary_that_cannot_update_has_ship_give_the_version_up(self):
        _, digest = self.shippable()
        # A run from before the release was published is about another build, or none.
        (self.root / "canary-runs").write_text(json.dumps([{
            "databaseId": 500, "attempt": 1, "status": "completed", "displayTitle": "Canary 0.2.4", "url": "fixture"}]))
        self.canaries(None, 500, mac="failed", linux="failed")
        self.canaries(digest, 501, mac="failed", linux="not run")
        # A failure to fetch the result is not one to find it.
        (self.root / "early-run-download").write_text("HTTP 502\n")
        result = self.release("ship", "--yes")
        self.assertEqual(result.returncode, 1)
        self.assertIn("v0.2.4 stays a nightly that nobody is offered: a canary could not update to it "
                      "(https://github.com/CarsonBurke/cagents/actions/runs/501)", result.stderr)
        self.assertEqual([line.split()[3] for line in self.publications()], ["--promote"])
        create = next(line for line in self.log("gh.log") if line.startswith("pr create"))
        self.assertIn("--title chore(release): start 0.2.5, abandoning v0.2.4", create)
        self.assertIn(self.landing(), self.log("calls.log"))
        show = lambda path: self.git("show", f"release/bump-0.2.5:{path}", cwd=self.origin)
        self.assertIn('version = "0.2.5"', show("Cargo.toml"))
        self.assertRegex(show("scripts/release-metadata"), r'# a canary could not update to it[^"]*"v0\.2\.4",\n}\)')
        self.assertEqual([entry["tag"] for entry in json.loads(show("website/releases.json"))], ["v0.2.5"])
        self.assertEqual(sum(line.startswith("workflow run") for line in self.log("gh.log")), 1)

        # That did not land, and the canaries, run again, pass: the same pull request no longer gives it up.
        (self.root / "open-pr").write_text("77 chore(release): start 0.2.5, abandoning v0.2.4\n")
        result = self.release("ship", "--canaries", self.canaries(digest))
        self.assertEqual(result.returncode, 0, result.stderr)
        edited = next(line for line in self.log("gh.log") if line.startswith("pr edit"))
        self.assertIn("pr edit 77 -R CarsonBurke/cagents --title chore(release): start 0.2.5 after v0.2.4", edited)
        self.assertNotIn('"v0.2.4",', show("scripts/release-metadata"))
        self.assertEqual([entry["tag"] for entry in json.loads(show("website/releases.json"))], ["v0.2.4"])

    def test_ship_waits_until_github_shows_what_it_was_asked_for(self):
        _, digest = self.shippable()
        self.canaries(digest, 501)
        run = {"databaseId": 7, "attempt": 1, "status": "completed", "conclusion": "cancelled", "displayTitle": "Release", "url": "its page"}
        # No run right after the push, then no answer, then the run; and once its
        # failed jobs were started again, at first still the attempt before.
        ended, again = json.dumps([run]), json.dumps([run | {"attempt": 2, "status": "in_progress"}])
        (self.root / "early-run-list").write_text("\n".join(
            ["[]", "HTTP 502", ended, ended, ended, "HTTP 502", ended, again]) + "\n")
        (self.root / "rerun-runs").write_text(json.dumps([run | {"attempt": 2, "conclusion": "success"}]))
        (self.root / "run-jobs-7").write_text(json.dumps({"jobs": [{"name": "Sign", "status": "completed", "conclusion": "cancelled"}]}))
        (self.root / "qualified-artifacts-7").write_text('{"artifacts": []}')
        result = self.release("ship", "--yes")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(sum(line.startswith("run rerun 7 -R") for line in self.log("gh.log")), 1)
        self.assertEqual((self.root / "early-run-list").read_text(), "")

    def test_a_draft_whose_run_cannot_be_read_is_not_made_again(self):
        self.shippable()
        run = {"databaseId": 7, "attempt": 1, "status": "completed", "conclusion": "cancelled", "displayTitle": "Release", "url": "its page"}
        (self.root / "runs").write_text(json.dumps([run]))
        refused = self.release("ship", "--yes")
        self.assertEqual(refused.returncode, 1)
        self.assertIn("cannot read the jobs of the release workflow run of v0.2.4 (its page); run ship again to go on", refused.stderr)
        self.assertFalse(any(line.startswith("run rerun") for line in self.log("gh.log")))

    def test_the_next_version_starts_from_any_checkout_after_an_interruption(self):
        sha, digest = self.shippable()
        self.canaries(digest, 501)
        (self.root / "early-pr-create").write_text("HTTP 502\n")
        broken = self.release("ship", "--yes")
        self.assertEqual(broken.returncode, 1)
        self.assertIn("cannot open the pull request from release/bump-0.2.5", broken.stderr)
        self.assertTrue((self.repo / ".worktrees/release-bump-0.2.5").exists())
        # Main's tooling moved meanwhile, so ship goes on in its own worktree.
        (self.repo / "scripts/release-notice").write_text("new\n")
        self.commit("chore(release): change the tooling")
        self.git("push", "-q", "origin", "main")
        self.git("checkout", "-q", "--detach", sha)
        result = self.release("ship")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Going on with the release tooling of main", result.stdout)
        self.assertIn(self.landing(), self.log("calls.log"))

    def test_ship_releases_only_the_version_main_declares(self):
        self.qualified({self.fix: True})
        manifest = self.repo / "Cargo.toml"
        manifest.write_text(manifest.read_text().replace('version = "0.2.4"', 'version = "0.3.0"'))
        self.commit("chore(release): start 0.3.0")
        self.git("push", "-q", "origin", "main")
        refused = self.release("ship", "--yes")
        self.assertEqual(refused.returncode, 1)
        self.assertIn("still declares 0.2.4, but main declares 0.3.0", refused.stderr)
        self.assertEqual(self.git("tag", "--list", "v0.2.4", cwd=self.origin), "")
        # Nor does giving a version up that main has left behind pass for done.
        self.git("push", "-q", "origin", f"{self.fix}:refs/tags/v0.2.4")
        gave_up = self.release("abandon", "0.2.4", "--reason", "It never started.", "--yes")
        self.assertEqual(gave_up.returncode, 1)
        self.assertIn("main declares 0.3.0 already and does not list v0.2.4 as abandoned", gave_up.stderr)

    def test_canaries_that_did_not_finish_say_nothing_about_the_release(self):
        _, digest = self.shippable()
        # One from before the tag left nothing. The one started with the tag got no
        # Mac, and the one started after publication leaves nothing.
        (self.root / "canary-runs").write_text(json.dumps([{
            "databaseId": 500, "attempt": 1, "status": "completed", "displayTitle": "Canary 0.2.4", "url": "fixture"}]))
        self.canaries(digest, 501, mac="not run")
        refused = self.release("ship", "--yes")
        self.assertEqual(refused.returncode, 1)
        self.assertIn("the canaries of v0.2.4 did not finish, so it stays a nightly", refused.stderr)
        self.assertEqual(sum(line.startswith("workflow run") for line in self.log("gh.log")), 2)
        self.assertFalse(any(line.startswith("land-pr") for line in self.log("calls.log")))
        # Another build's canaries don't count either.
        self.canaries("0" * 64, 502, mac="failed")
        self.assertIn("did not finish", self.release("ship").stderr)
        self.canaries(digest, 504)
        result = self.release("ship")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_canaries_that_cannot_start_with_the_tag_start_once_it_is_published(self):
        _, digest = self.shippable()
        self.canaries(digest, 501)
        (self.root / "early-workflow-run").write_text("HTTP 502\n")
        result = self.release("ship", "--yes")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("The canaries of v0.2.4 start once it is published.", result.stdout)
        self.assertEqual(sum(line.startswith("workflow run") for line in self.log("gh.log")), 2)

    def test_ship_takes_canaries_run_by_hand_while_main_has_no_workflow_for_them(self):
        _, digest = self.shippable(canaries=False)
        waiting = self.release("ship", "--yes")
        self.assertEqual(waiting.returncode, 1, waiting.stderr)
        self.assertIn(f'"metadata_sha256": "{digest}"', waiting.stdout)
        self.assertIn("does not say that both canaries updated",
                      self.release("ship", "--canaries", self.canaries(digest, mac="not run")).stderr)
        passed = self.canaries(digest)
        result = self.release("ship", "--canaries", passed)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("v0.2.4 is out as a nightly", result.stdout)

    def test_ship_from_an_old_checkout_goes_on_with_mains_tooling(self):
        self.shippable()
        self.git("checkout", "-q", "--detach")
        (self.repo / "scripts/land-pr").write_text("#!/bin/sh\nexit 9\n")
        for _ in range(2):
            result = self.release("ship", "--dry-run")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn(f"Going on with the release tooling of main, in {self.repo}/.worktrees/ship.", result.stdout)
            self.assertIn("v0.2.4 would be", result.stdout)
        (self.root / "bundles").mkdir(exist_ok=True)
        with (self.root / "bundles/.ship.lock").open("w") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            self.assertIn("another release ship is running", self.release("ship", "--dry-run").stderr)

    def write_canary_part(self, run_id, name, *, platform, digest, to_this="passed", from_this="not run", runner=None):
        dest = self.root / f"canary-parts-stage-{run_id}" / name / "part.json"
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_text(json.dumps({
            "version": "0.2.4",
            "platform": platform,
            "runner": runner or name,
            "from_version": "0.2.3",
            "metadata_sha256": digest,
            "to_this": to_this,
            "from_this": from_this,
            "reason": "ok" if to_this == "passed" else "boom",
            "timings_ms": {},
            "details": {},
        }))

    def test_ship_takes_early_canary_pass_from_parts_and_cancels_spare_twin(self):
        _, digest = self.shippable()
        (self.root / "canary-stay-running").touch()
        self.write_canary_part(501, "canary-part-linux", platform=TARGET, digest=digest, to_this="passed")
        self.write_canary_part(501, "canary-part-macos-26", platform="aarch64-apple-darwin", digest=digest, to_this="passed")
        # Poll 1: nothing yet; Poll 2: linux only; Poll 3: linux unchanged (must not re-download);
        # Poll 4: linux + macos-26 -> verdict immediately while run is still in_progress.
        (self.root / "canary-artifacts-seq-501").write_text("\n".join([
            json.dumps({"artifacts": []}),
            json.dumps({"artifacts": [{"id": 10, "name": "canary-part-linux", "expired": False}]}),
            json.dumps({"artifacts": [{"id": 10, "name": "canary-part-linux", "expired": False}]}),
            json.dumps({"artifacts": [
                {"id": 10, "name": "canary-part-linux", "expired": False},
                {"id": 11, "name": "canary-part-macos-26", "expired": False},
            ]}),
        ]) + "\n")
        result = self.release("ship", "--yes")
        self.assertEqual(result.returncode, 0, result.stderr)
        gh_calls = self.log("gh.log")
        part_downloads = [line for line in gh_calls if "run download 501" in line and "-p canary-part-*" in line]
        self.assertEqual(len(part_downloads), 2)
        self.assertFalse(any("run download 501" in line and "-n canaries" in line for line in gh_calls))
        self.assertIn("run cancel 501 -R CarsonBurke/cagents", gh_calls)
        self.assertEqual(self.publications(), [f"publish-release --version 0.2.4 --promote {digest}"])

    def test_ship_takes_early_canary_failure_from_parts_and_cancels_run(self):
        _, digest = self.shippable()
        (self.root / "canary-stay-running").touch()
        self.write_canary_part(501, "canary-part-linux", platform=TARGET, digest=digest, to_this="failed")
        (self.root / "canary-artifacts-seq-501").write_text(
            json.dumps({"artifacts": [{"id": 20, "name": "canary-part-linux", "expired": False}]}) + "\n"
        )
        result = self.release("ship", "--yes")
        self.assertEqual(result.returncode, 1)
        self.assertIn("a canary could not update to it", result.stderr)
        self.assertIn("run cancel 501 -R CarsonBurke/cagents", self.log("gh.log"))
        self.assertEqual([line.split()[3] for line in self.publications()], ["--promote"])

    def test_ship_resume_reuses_parts_when_cancelled_canary_run_lacks_merged_artifact(self):
        sha, digest = self.shippable()
        self.git("tag", "-a", "v0.2.4", "-m", "v0.2.4", sha)
        self.git("push", "-q", "origin", "v0.2.4")
        self.state("prerelease")
        # Previous ship got an early pass and cancelled run 501 before merge ran.
        (self.root / "canary-runs").write_text(json.dumps([{
            "databaseId": 501, "attempt": 1, "status": "completed",
            "displayTitle": "Canary 0.2.4", "url": "https://github.com/CarsonBurke/cagents/actions/runs/501",
        }]))
        self.write_canary_part(501, "canary-part-linux", platform=TARGET, digest=digest, to_this="passed")
        self.write_canary_part(501, "canary-part-macos-26", platform="aarch64-apple-darwin", digest=digest, to_this="passed")
        (self.root / "canary-artifacts-seq-501").write_text(
            json.dumps({"artifacts": [
                {"id": 30, "name": "canary-part-linux", "expired": False},
                {"id": 31, "name": "canary-part-macos-26", "expired": False},
            ]}) + "\n"
        )
        result = self.release("ship", "--yes")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.publications(), [])
        # Offering it reads the same result, and starts no machines either.
        offered = self.release("offer", "0.2.4", "--yes")
        self.assertEqual(offered.returncode, 0, offered.stderr)
        self.assertEqual(sum(line.startswith("workflow run") for line in self.log("gh.log")), 0)
        self.assertRegex(self.publications()[0], f"publish-release --version 0.2.4 --offer {digest} --canaries /.*/501-1/canaries.json")

    def test_ship_cancels_active_same_version_qualifications_but_leaves_next_version_alone(self):
        sha, digest = self.shippable()
        self.canaries(digest, 501)
        # Create a commit on a separate ref declaring 0.2.5 (next version) so version_at resolves it.
        manifest = self.repo / "Cargo.toml"
        original_manifest = manifest.read_text()
        self.git("checkout", "-q", "-b", "next-version-ref")
        manifest.write_text(original_manifest.replace('version = "0.2.4"', 'version = "0.2.5"'))
        next_sha = self.commit("chore(release): start 0.2.5")
        self.git("checkout", "-q", "main")
        existing = json.loads((self.root / "qualified-runs").read_text())["workflow_runs"]
        existing.extend([
            {"id": 901, "status": "in_progress", "conclusion": None, "display_title": f"Qualify {self.fix}", "head_sha": self.fix},
            {"id": 902, "status": "queued", "conclusion": None, "display_title": "Release", "head_sha": sha},
            {"id": 903, "status": "queued", "conclusion": None, "display_title": f"Qualify {next_sha}", "head_sha": next_sha},
            {"id": 904, "status": "queued", "conclusion": None, "display_title": f"Qualify {'f' * 40}", "head_sha": "f" * 40},
        ])
        (self.root / "qualified-runs").write_text(json.dumps({"workflow_runs": existing}))
        # Their Macs work in runs of their own.
        (self.root / "macos-runs").write_text(json.dumps({"workflow_runs": [
            {"id": number, "status": status, "display_title": f"Apple Silicon {commit} for run {number - 10}", "head_sha": sha}
            for number, status, commit in ((911, "in_progress", self.fix), (912, "completed", self.fix),
                                           (913, "queued", next_sha))]}))
        result = self.release("ship", "--yes")
        self.assertEqual(result.returncode, 0, result.stderr)
        cancels = [line for line in self.log("gh.log") if line.startswith("run cancel ")]
        self.assertIn("run cancel 901 -R CarsonBurke/cagents", cancels)
        self.assertIn("run cancel 902 -R CarsonBurke/cagents", cancels)
        self.assertFalse(any("run cancel 903 " in line for line in cancels))
        self.assertFalse(any("run cancel 904 " in line for line in cancels))
        self.assertEqual([line for line in cancels if "cancel 91" in line], ["run cancel 911 -R CarsonBurke/cagents"])

    def test_ship_does_not_poison_cache_on_shortfall_and_falls_back_on_reruns_or_corrupt_parts(self):
        # 1. Download shortfall: API lists 2 parts, first download returns only 1.
        #    LAST_PART_KEY must not be poisoned, so the next poll retries and passes.
        _, digest = self.shippable()
        (self.root / "canary-stay-running").touch()
        self.write_canary_part(501, "canary-part-linux", platform=TARGET, digest=digest, to_this="passed")
        self.write_canary_part(501, "canary-part-macos-26", platform="aarch64-apple-darwin", digest=digest, to_this="passed")
        (self.root / "canary-part-shortfall-501").touch()
        (self.root / "canary-artifacts-seq-501").write_text(
            json.dumps({"artifacts": [
                {"id": 10, "name": "canary-part-linux", "expired": False},
                {"id": 11, "name": "canary-part-macos-26", "expired": False},
            ]}) + "\n"
        )
        result = self.release("ship", "--yes")
        self.assertEqual(result.returncode, 0, result.stderr)
        part_downloads = [line for line in self.log("gh.log") if "run download 501" in line and "-p canary-part-*" in line]
        self.assertEqual(len(part_downloads), 2)
        self.assertIn("run cancel 501 -R CarsonBurke/cagents", self.log("gh.log"))

        # 2. Attempt > 1 ignores canary-part-* (which may hold stale attempt-1 failures)
        #    and waits for the merge job's canaries artifact.
        self.state("prerelease")
        (self.root / "canary-stay-running").unlink()
        (self.root / "gh.log").write_text("")
        (self.root / "canary-runs").write_text(json.dumps([{
            "databaseId": 505, "attempt": 2, "status": "in_progress",
            "displayTitle": "Canary 0.2.4", "url": "https://github.com/CarsonBurke/cagents/actions/runs/505",
        }]))
        self.write_canary_part(505, "canary-part-linux", platform=TARGET, digest=digest, to_this="failed")
        (self.root / "canary-artifacts-seq-505").write_text(
            json.dumps({"artifacts": [{"id": 50, "name": "canary-part-linux", "expired": False}]}) + "\n"
        )
        self.canaries(digest, 505, linux="passed", mac="passed")
        result = self.release("ship", "--yes")
        self.assertEqual(result.returncode, 0, result.stderr)
        gh_calls = self.log("gh.log")
        self.assertFalse(any("run download 505" in line and "-p canary-part-*" in line for line in gh_calls))
        self.assertTrue(any("run download 505" in line and "-n canaries" in line for line in gh_calls))

        # 3. Corrupt part JSON falls back cleanly to merge's canaries artifact.
        self.state("prerelease")
        (self.root / "gh.log").write_text("")
        (self.root / "canary-runs").write_text(json.dumps([{
            "databaseId": 506, "attempt": 1, "status": "in_progress",
            "displayTitle": "Canary 0.2.4", "url": "https://github.com/CarsonBurke/cagents/actions/runs/506",
        }]))
        corrupt = self.root / "canary-parts-stage-506/canary-part-linux/part.json"
        corrupt.parent.mkdir(parents=True, exist_ok=True)
        corrupt.write_text("{not valid json")
        (self.root / "canary-artifacts-seq-506").write_text(
            json.dumps({"artifacts": [{"id": 60, "name": "canary-part-linux", "expired": False}]}) + "\n"
        )
        self.canaries(digest, 506, linux="passed", mac="passed")
        result = self.release("ship", "--yes")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(any("run download 506" in line and "-n canaries" in line for line in self.log("gh.log")))

    def test_abandon_gives_up_only_a_tag_that_was_never_offered(self):
        self.shippable()
        self.assertIn("needs --reason TEXT", self.release("abandon", "0.2.4", "--yes").stderr)
        give_up = ("abandon", "0.2.4", "--reason", "Its draft could not be signed.")
        self.assertIn("its number is still free", self.release(*give_up).stderr)
        self.git("push", "-q", "origin", "main:refs/tags/v0.2.4")
        self.assertIn("not given up", self.release(*give_up, stdin="0.2.5\n").stderr)
        self.state("published")
        self.assertIn("is offered to everybody", self.release(*give_up, "--yes").stderr)
        (self.root / "release-state").unlink()
        result = self.release(*give_up, stdin="0.2.4\n")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(self.landing(), self.log("calls.log"))


if __name__ == "__main__":
    unittest.main()
