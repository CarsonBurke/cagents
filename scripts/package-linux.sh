#!/bin/sh
set -eu

PROGRAM=package-linux.sh
SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
ROOT_DIR=$(dirname -- "$SCRIPT_DIR")
DIST_DIR=${CAGENTS_DIST_DIR:-"$ROOT_DIR/dist"}
SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-0}
VARIANT=full
# Cargo profile for the packaged executables; `local` keeps release identity.
PROFILE=${CAGENTS_CARGO_PROFILE:-release}
ARCHIVE_ONLY=0
EDITOR_DESKTOP_ID=io.github.cagents.ceditor
BINARIES='cagents cagents-ui cagentsd cagents-dictate'
# The full variant's CEF browser host and the Chromium runtime it loads live
# in bin/browser/, beside the shipped CEF distribution (scripts/cef-dist).
# This table maps each library they need from the system to its package.
BROWSER_DEPENDS=$ROOT_DIR/packaging/cef-runtime-depends
STAGE=
PACKAGE_STAGE=
REUSE_DICTATE=
ONLY_PRODUCTS=

fail() {
    printf '%s: %s\n' "$PROGRAM" "$*" >&2
    exit 1
}

USAGE='usage: package-linux.sh [--variant full|browserless] [--archive-only]'
while [ "$#" -gt 0 ]; do
    case $1 in
        --variant|--stage|--package-stage|--reuse-dictate|--only)
            [ "$#" -ge 2 ] && [ -n "$2" ] || fail "$USAGE"
            case $1 in
                --variant) VARIANT=$2 ;;
                --stage) STAGE=$2 ;;
                --package-stage) PACKAGE_STAGE=$2 ;;
                --reuse-dictate) REUSE_DICTATE=$2 ;;
                --only) ONLY_PRODUCTS=$2 ;;
            esac
            shift 2
            ;;
        # The portable archive and its checksums are all install.sh needs.
        --archive-only)
            ARCHIVE_ONLY=1
            shift
            ;;
        *) fail "$USAGE" ;;
    esac
done
# The isolated release driver stages exact Cargo outputs so another variant
# can build while this one packs its archives.
if [ -n "$STAGE$PACKAGE_STAGE" ]; then
    [ "$PROFILE" = release ] && [ "$ARCHIVE_ONLY" = 0 ] &&
        [ "${CAGENTS_SKIP_BUILD:-0}" != 1 ] || fail 'invalid staged release options'
    [ -z "$STAGE" ] || [ -z "$PACKAGE_STAGE" ] || fail 'select one release stage'
fi
if [ -n "$REUSE_DICTATE" ]; then
    [ -n "$STAGE" ] && [ "$VARIANT" = browserless ] && [ -x "$REUSE_DICTATE" ] ||
        fail 'reusing the dictation helper requires a browserless build stage and an executable'
fi
if [ -n "$ONLY_PRODUCTS" ]; then
    [ -n "$STAGE" ] || fail '--only requires --stage'
    case $ONLY_PRODUCTS in
        *[!0-9A-Za-z,-]*) fail "unsafe --only product list: $ONLY_PRODUCTS" ;;
    esac
fi
want_product() {
    if [ -z "$ONLY_PRODUCTS" ]; then
        return 0
    fi
    case ",$ONLY_PRODUCTS," in
        *",$1,"*) return 0 ;;
        *) return 1 ;;
    esac
}
if [ -n "$ONLY_PRODUCTS" ]; then
    old_ifs=$IFS
    IFS=,
    set -f
    for item in $ONLY_PRODUCTS; do
        case $item in
            cagents|cagentsd|cagents-ui|cagents-dictate) ;;
            ceditor|cagents-browser) [ "$VARIANT" = full ] || fail "--only $item requires --variant full" ;;
            *) set +f; IFS=$old_ifs; fail "unknown --only product: $item" ;;
        esac
    done
    set +f
    IFS=$old_ifs
fi
case $PROFILE in
    ''|*[!0-9A-Za-z_-]*) fail "unsafe Cargo profile: $PROFILE" ;;
esac
[ "$(uname -s)" = Linux ] || fail 'packaging is supported only on Linux'
[ "$(uname -m)" = x86_64 ] || fail 'packaging is supported only on x86_64'
case $(getconf GNU_LIBC_VERSION 2>/dev/null || :) in
    glibc\ *) ;;
    *) fail 'packaging requires a glibc host' ;;
esac

# Release names describe an explicitly supported native target, not whichever
# platform happened to invoke the packager. Add ports only with a real build lane.
RELEASE_TARGET=${CAGENTS_RELEASE_TARGET:-x86_64-unknown-linux-gnu}
case $RELEASE_TARGET in
    x86_64-unknown-linux-gnu) DEB_ARCH=amd64 ;;
    *) fail "unsupported release target: $RELEASE_TARGET" ;;
esac
case ${CARGO_BUILD_TARGET:-} in
    '') ;;
    *) fail 'unset CARGO_BUILD_TARGET; this script packages native release binaries' ;;
esac

if [ -z "${VERSION:-}" ]; then
    VERSION=$(sed -n '/^\[package\]/,/^\[/{s/^version = "\([^"]*\)"/\1/p;}' "$ROOT_DIR/Cargo.toml" | sed -n '1p')
fi
case $VERSION in
    ''|[!0-9]*|*..*|*[!0-9A-Za-z.+~-]*) fail "unsafe package version: $VERSION" ;;
esac

case $VARIANT in
    full)
        TARGET_DIR=${CARGO_TARGET_DIR:-"$ROOT_DIR/target"}
        TOP_LEVEL=cagents-$VERSION
        ARCHIVE_NAME=cagents-$VERSION-$RELEASE_TARGET.tar.gz
        DEB_NAME=cagents_${VERSION}_${DEB_ARCH}.deb
        PACKAGE_NAME=cagents
        PACKAGE_SUMMARY='coding-agent workspace for Wayland'
        PACKAGE_DESCRIPTION=' cagents organizes coding-agent sessions, repositories, worktrees,
 terminals, and integrated browser surfaces in one desktop workspace.'
        COMMAND_NAME=cagents
        DESKTOP_ID=dev.cagents.Cagents
        CHECKSUM_NAME=SHA256SUMS
        SIZE_NAME=cagents-$VERSION-sizes.txt
        EXTRA_DEPENDS=', libegl1'
        OTHER_PACKAGE=cagents-browserless
        BINARIES="$BINARIES ceditor"
        ;;
    browserless)
        TARGET_DIR=${CARGO_TARGET_DIR:-"$ROOT_DIR/target/browserless"}
        TOP_LEVEL=cagents-browserless-$VERSION
        ARCHIVE_NAME=cagents-browserless-$VERSION-$RELEASE_TARGET.tar.gz
        DEB_NAME=cagents-browserless_${VERSION}_${DEB_ARCH}.deb
        PACKAGE_NAME=cagents-browserless
        PACKAGE_SUMMARY='browserless coding-agent workspace for Wayland'
        PACKAGE_DESCRIPTION=' cagents without the integrated Servo browser; saved browser cards
 remain available for opening in the system browser.'
        COMMAND_NAME=cagents-browserless
        DESKTOP_ID=dev.cagents.Cagents.Browserless
        CHECKSUM_NAME=SHA256SUMS-browserless
        SIZE_NAME=cagents-browserless-$VERSION-sizes.txt
        EXTRA_DEPENDS=', xdg-utils'
        OTHER_PACKAGE=cagents
        ;;
    *) fail "unknown package variant: $VARIANT" ;;
esac

for command in awk cargo date gzip install mktemp mv od readelf sed sha256sum sort strip tar touch tr wc; do
    command -v "$command" >/dev/null 2>&1 || fail "required command not found: $command"
done
[ "$ARCHIVE_ONLY" = 1 ] || command -v dpkg-deb >/dev/null 2>&1 || fail 'required command not found: dpkg-deb'
if [ "$ARCHIVE_ONLY" = 1 ]; then
    GZIP_LEVEL=-1
else
    GZIP_LEVEL=-8
fi

BUILD_SECONDS=skipped
EDITOR_BUILD_SECONDS=0
BROWSER_BUILD_SECONDS=0
if [ -n "$PACKAGE_STAGE" ]; then
    CLI_BINARY=$PACKAGE_STAGE/cagents
    HOST_BINARY=$PACKAGE_STAGE/cagentsd
    UI_BINARY=$PACKAGE_STAGE/cagents-ui
    DICTATE_BINARY=$PACKAGE_STAGE/cagents-dictate
    if [ "$VARIANT" = full ]; then
        EDITOR_BINARY=$PACKAGE_STAGE/ceditor
        BROWSER_BINARY=$PACKAGE_STAGE/cagents-browser
        EDITOR_BUILD_SECONDS=$(cat "$PACKAGE_STAGE/editor-build-seconds")
        BROWSER_BUILD_SECONDS=$(cat "$PACKAGE_STAGE/browser-build-seconds")
        case $EDITOR_BUILD_SECONDS in
            ''|*[!0-9]*) fail 'invalid staged editor build time' ;;
        esac
        case $BROWSER_BUILD_SECONDS in
            ''|*[!0-9]*) fail 'invalid staged browser host build time' ;;
        esac
    fi
    BUILD_SECONDS=$(cat "$PACKAGE_STAGE/build-seconds")
    RESOLVED_PACKAGE_IDS=$(cat "$PACKAGE_STAGE/resolved-package-ids")
    case $BUILD_SECONDS in
        ''|*[!0-9]*) fail 'invalid staged build time' ;;
    esac
    case $RESOLVED_PACKAGE_IDS in
        ''|*[!0-9]*) fail 'invalid staged package count' ;;
    esac
elif [ "${CAGENTS_SKIP_BUILD:-0}" != 1 ]; then
    BUILD_STARTED=$(date +%s)
    [ -x /usr/bin/python3 ] || fail 'required command not found: /usr/bin/python3'
    command -v zig >/dev/null 2>&1 || fail 'required command not found: zig'
    # Native build scripts run outside the repository and cannot rely on a mise
    # shim rediscovering mise.toml. Resolve the real executable up front.
    ZIG_ENV=$(zig env) || fail 'could not inspect the Zig installation'
    ZIG_EXECUTABLE=$(printf '%s\n' "$ZIG_ENV" | sed -n \
        -e 's/^[[:space:]]*"zig_exe":[[:space:]]*"\([^"]*\)",\{0,1\}[[:space:]]*$/\1/p' \
        -e 's/^[[:space:]]*\.zig_exe[[:space:]]*=[[:space:]]*"\([^"]*\)",\{0,1\}[[:space:]]*$/\1/p')
    case $ZIG_EXECUTABLE in
        /*) ;;
        *) fail 'zig env did not report an absolute zig_exe' ;;
    esac
    [ -x "$ZIG_EXECUTABLE" ] || fail "zig executable is not runnable: $ZIG_EXECUTABLE"
    PATH=${ZIG_EXECUTABLE%/*}:$PATH
    export PATH

    # The archive is named after the version's build metadata (the part after
    # `+`, e.g. `local.3d80e6d`), and the binaries inside it report the same
    # string from `--version`. A bare release version carries none, and the
    # binaries then take the checkout's metadata instead, so a dirty or
    # untagged tree cannot pass for the release. Leave the variable unset
    # rather than empty: Cargo tracks set-but-empty as a different value, and
    # the editor package would rebuild the same binaries just to see it unset
    # again. A build gate's marker, inherited, would have build.rs skip the
    # checkout.
    if [ "${VERSION#*+}" != "$VERSION" ]; then
        CAGENTS_BUILD_METADATA=${VERSION#*+}
        export CAGENTS_BUILD_METADATA
    else
        unset CAGENTS_BUILD_METADATA
    fi
    unset CAGENTS_BUILD_METADATA_SUPPLIED

    # Link the dictation helper against sherpa-onnx's verified libraries,
    # never ones its build script downloads unchecked, unless the caller
    # names the libraries to use.
    if want_product cagents-dictate && [ -z "$REUSE_DICTATE" ] && [ -z "${SHERPA_ONNX_LIB_DIR:-}" ]; then
        SHERPA_ONNX_LIB_DIR=$("$SCRIPT_DIR/sherpa-onnx-libs" "${CAGENTS_SHERPA_ONNX_CACHE_DIR:-$TARGET_DIR/sherpa-onnx}") \
            || fail 'could not provide the verified sherpa-onnx libraries'
    fi
    if [ -n "${SHERPA_ONNX_LIB_DIR:-}" ]; then
        export SHERPA_ONNX_LIB_DIR
    fi

    build_target() {
        product=$1
        shift
        if [ -n "${CAGENTS_RELEASE_CARGO_TIMINGS_DIR:-}" ]; then
            set -- "$@" --timings
        fi
        ghostty_guard=
        if [ "$product" = cagentsd ] && [ -n "$STAGE" ]; then ghostty_guard=1; fi
        artifact=$(/usr/bin/python3 "$SCRIPT_DIR/build-ceditor-product" "$product" \
            ${ghostty_guard:+--check-ghostty-baseline} \
            --manifest-path "$ROOT_DIR/Cargo.toml" \
            --locked \
            --profile "$PROFILE" \
            --target-dir "$TARGET_DIR" \
            --target "$RELEASE_TARGET" \
            "$@") || return "$?"
        if [ -n "${CAGENTS_RELEASE_CARGO_TIMINGS_DIR:-}" ]; then
            cp -- "$TARGET_DIR/cargo-timings/cargo-timing.html" \
                "$CAGENTS_RELEASE_CARGO_TIMINGS_DIR/$VARIANT-$product.html" || return "$?"
        fi
        printf '%s\n' "$artifact"
    }

    CLI_BINARY=
    HOST_BINARY=
    UI_BINARY=
    DICTATE_BINARY=
    EDITOR_BINARY=
    # Keep package feature sets disjoint. A single invocation would unify
    # package features and compile/link both host and UI implementation graphs.
    # Override config build.target with the validated native release target and
    # use Cargo's exact executable paths, including configured output layouts.
    if [ "$VARIANT" = browserless ]; then
        if want_product cagents; then
            CLI_BINARY=$(build_target cagents --no-default-features -p cagents-cli --bin cagents)
        fi
        if want_product cagentsd; then
            HOST_BINARY=$(build_target cagentsd --no-default-features -p cagents-host --bin cagentsd)
        fi
        if want_product cagents-ui; then
            UI_BINARY=$(build_target cagents-ui -p cagents-ui --bin cagents-ui)
        fi
    else
        if want_product cagents; then
            CLI_BINARY=$(build_target cagents -p cagents-cli --bin cagents)
        fi
        if want_product cagentsd; then
            HOST_BINARY=$(build_target cagentsd -p cagents-host --bin cagentsd)
        fi
        if want_product cagents-ui; then
            UI_BINARY=$(build_target cagents-ui -p cagents-ui --features integrated-browser --bin cagents-ui)
        fi
    fi
    # Both variants ship the same helper: it has no browser.
    if want_product cagents-dictate; then
        DICTATE_BINARY=$REUSE_DICTATE
        if [ -z "$DICTATE_BINARY" ]; then
            DICTATE_BINARY=$(build_target cagents-dictate -p cagents-dictate --features engine --bin cagents-dictate)
        fi
    fi
    if [ "$VARIANT" = full ] && want_product ceditor; then
        EDITOR_BUILD_STARTED=$(date +%s)
        set --
        if [ -n "$STAGE" ]; then
            # The release builds browserless UI later. Match its Tokio features
            # so Cargo can reuse the shared Cagents and libcosmic libraries.
            set -- --features tokio/signal
        fi
        EDITOR_BINARY=$(build_target ceditor --package ceditor "$@" --bin ceditor)
        EDITOR_BUILD_SECONDS=$(($(date +%s) - EDITOR_BUILD_STARTED))
    fi
    if [ "$VARIANT" = full ] && want_product cagents-browser; then
        # Its own invocation: the host alone resolves CEF. Its RUNPATH is
        # exactly $ORIGIN, naming no directory of this machine, and the
        # vendored cef-dll-sys prepares the pinned distribution it links.
        BROWSER_BUILD_STARTED=$(date +%s)
        CAGENTS_CEF_RUNPATH=origin
        export CAGENTS_CEF_RUNPATH
        BROWSER_BINARY=$(build_target cagents-browser --no-default-features -p cagents-browser \
            --features engine --bin cagents-browser)
        unset CAGENTS_CEF_RUNPATH
        BROWSER_BUILD_SECONDS=$(($(date +%s) - BROWSER_BUILD_STARTED))
    fi
    BUILD_FINISHED=$(date +%s)
    BUILD_SECONDS=$((BUILD_FINISHED - BUILD_STARTED))
else
    # Explicit prebuilt mode retains its native release layout.
    CLI_BINARY=$TARGET_DIR/$PROFILE/cagents
    HOST_BINARY=$TARGET_DIR/$PROFILE/cagentsd
    UI_BINARY=$TARGET_DIR/$PROFILE/cagents-ui
    DICTATE_BINARY=$TARGET_DIR/$PROFILE/cagents-dictate
    EDITOR_BINARY=$TARGET_DIR/$PROFILE/ceditor
    BROWSER_BINARY=$TARGET_DIR/$PROFILE/cagents-browser
    if [ "$VARIANT" = full ]; then
        EDITOR_BUILD_SECONDS=skipped
        BROWSER_BUILD_SECONDS=skipped
    fi
fi

# Only the release size report reads this. Compute it during full stage builds
# and during the UI shard (whose CARGO_HOME is already warm) so assembly needs
# no network or Cargo checkout.
if [ "$ARCHIVE_ONLY" = 0 ] && [ -z "$PACKAGE_STAGE" ] && { [ -z "$ONLY_PRODUCTS" ] || want_product cagents-ui; }; then
    # Report the package's whole resolved graph: the union of the lanes built above.
    # `cargo tree` only reads Cargo.lock, so unifying the features here resolves
    # nothing that a build would compile. Never copy these feature sets into a
    # build command.
    if [ "$VARIANT" = browserless ]; then
        RESOLVED_PACKAGE_IDS=$(
            cargo tree --manifest-path "$ROOT_DIR/Cargo.toml" --locked \
                -p cagents-cli -p cagents-host -p cagents-ui -p cagents-dictate --no-default-features \
                --features cagents-dictate/engine \
                --edges normal --prefix none |
                sed -e 's/ (\*)$//' -e '/^$/d' |
                LC_ALL=C sort -u |
                wc -l
        )
    else
        RESOLVED_PACKAGE_IDS=$(
            cargo tree --manifest-path "$ROOT_DIR/Cargo.toml" --locked \
                -p cagents-cli -p cagents-host -p cagents-ui -p cagents-dictate -p ceditor \
                -p cagents-browser \
                --features cagents-ui/integrated-browser,cagents-dictate/engine,cagents-browser/engine \
                --edges normal --prefix none |
                sed -e 's/ (\*)$//' -e '/^$/d' |
                LC_ALL=C sort -u |
                wc -l
        )
    fi
    RESOLVED_PACKAGE_IDS=$((RESOLVED_PACKAGE_IDS))
fi

if want_product cagents; then [ -x "$CLI_BINARY" ] || fail "missing release binary: $CLI_BINARY"; fi
if want_product cagents-ui; then [ -x "$UI_BINARY" ] || fail "missing release binary: $UI_BINARY"; fi
if want_product cagentsd; then [ -x "$HOST_BINARY" ] || fail "missing release binary: $HOST_BINARY"; fi
if want_product cagents-dictate; then [ -x "$DICTATE_BINARY" ] || fail "missing release binary: $DICTATE_BINARY"; fi
if [ "$VARIANT" = full ] && want_product ceditor; then
    [ -x "$EDITOR_BINARY" ] || fail "missing release binary: $EDITOR_BINARY"
fi
if [ "$VARIANT" = full ] && want_product cagents-browser; then
    [ -x "$BROWSER_BINARY" ] || fail "missing release binary: $BROWSER_BINARY"
fi
if [ -n "$STAGE" ]; then
    mkdir -- "$STAGE"
    # Cargo may overwrite a reported executable the next time its name
    # builds with another feature set. Archive workers get their own copies.
    if want_product cagents; then cp --reflink=auto -- "$CLI_BINARY" "$STAGE/cagents"; fi
    if want_product cagentsd; then cp --reflink=auto -- "$HOST_BINARY" "$STAGE/cagentsd"; fi
    if want_product cagents-ui; then cp --reflink=auto -- "$UI_BINARY" "$STAGE/cagents-ui"; fi
    if want_product cagents-dictate; then cp --reflink=auto -- "$DICTATE_BINARY" "$STAGE/cagents-dictate"; fi
    if [ "$VARIANT" = full ] && want_product ceditor; then
        cp --reflink=auto -- "$EDITOR_BINARY" "$STAGE/ceditor"
        printf '%s\n' "$EDITOR_BUILD_SECONDS" > "$STAGE/editor-build-seconds"
    fi
    if [ "$VARIANT" = full ] && want_product cagents-browser; then
        cp --reflink=auto -- "$BROWSER_BINARY" "$STAGE/cagents-browser"
        printf '%s\n' "$BROWSER_BUILD_SECONDS" > "$STAGE/browser-build-seconds"
    fi
    printf '%s\n' "$BUILD_SECONDS" > "$STAGE/build-seconds"
    if [ -z "$ONLY_PRODUCTS" ] || want_product cagents-ui; then
        printf '%s\n' "$RESOLVED_PACKAGE_IDS" > "$STAGE/resolved-package-ids"
    fi
    exit 0
fi
if [ "${CAGENTS_SKIP_BUILD:-0}" = 1 ] || [ -n "$PACKAGE_STAGE" ]; then
    require_prebuilt_version() {
        # Preserve output through command substitution so extra lines cannot
        # disappear. Accept the exact line with or without its final newline.
        reported=$("$2" --version && printf '.') \
            || fail "could not verify prebuilt $1 version: $2"
        expected="$1 $VERSION"
        [ "$reported" = "$expected." ] \
            || [ "$reported" = "$(printf '%s\n.' "$expected")" ] \
            || fail "prebuilt $1 does not report requested version $VERSION: $2"
    }
    require_prebuilt_version cagents "$CLI_BINARY"
    require_prebuilt_version cagents-ui "$UI_BINARY"
    require_prebuilt_version cagentsd "$HOST_BINARY"
    require_prebuilt_version cagents-dictate "$DICTATE_BINARY"
    if [ "$VARIANT" = full ]; then
        require_prebuilt_version ceditor "$EDITOR_BINARY"
    fi
fi
# The CEF runtime the full package ships beside the browser host, exactly as
# scripts/cef-dist prepared and recorded it.
if [ "$VARIANT" = full ]; then
    CEF_RUNTIME=$("$SCRIPT_DIR/cef-dist" verify) \
        || fail 'the CEF distribution is not as scripts/cef-dist prepared it'
    if [ "${CAGENTS_SKIP_BUILD:-0}" = 1 ] || [ -n "$PACKAGE_STAGE" ]; then
        # Its RUNPATH is $ORIGIN; until it is packaged beside its runtime,
        # the loader finds libcef there only through the search path.
        (export LD_LIBRARY_PATH="$CEF_RUNTIME"; require_prebuilt_version cagents-browser "$BROWSER_BINARY")
    fi
fi

PROTOCOL_VERSION=$("$CLI_BINARY" daemon protocol-version) \
    || fail 'cannot inspect packaged daemon protocol'
case $PROTOCOL_VERSION in
    ''|*[!0-9]*) fail 'packaged CLI returned an invalid daemon protocol version' ;;
esac

WORK_DIR=$(mktemp -d "${TMPDIR:-/tmp}/cagents-package.XXXXXX")
OUTPUT_STAGE=
cleanup() {
    rm -rf -- "$WORK_DIR"
    if [ -n "$OUTPUT_STAGE" ]; then rm -rf -- "$OUTPUT_STAGE"; fi
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

PACKAGE_ROOT=$WORK_DIR/$TOP_LEVEL
BIN_DIR=$PACKAGE_ROOT/bin
SHARE_DIR=$PACKAGE_ROOT/share

install -d -m 0755 \
    "$BIN_DIR" \
    "$SHARE_DIR/applications" \
    "$SHARE_DIR/autostart" \
    "$SHARE_DIR/icons/hicolor/scalable/apps" \
    "$SHARE_DIR/icons/hicolor/128x128/apps" \
    "$SHARE_DIR/metainfo" \
    "$SHARE_DIR/doc/cagents"
install -m 0755 "$CLI_BINARY" "$BIN_DIR/cagents"
install -m 0755 "$UI_BINARY" "$BIN_DIR/cagents-ui"
install -m 0755 "$HOST_BINARY" "$BIN_DIR/cagentsd"
install -m 0755 "$DICTATE_BINARY" "$BIN_DIR/cagents-dictate"
install -m 0644 /dev/null "$BIN_DIR/.cagents-ui-lease-v1"
if [ "$VARIANT" = full ]; then
    install -m 0755 "$ROOT_DIR/packaging/cagents-uninstall" "$BIN_DIR/cagents-uninstall"
    install -m 0755 "$EDITOR_BINARY" "$BIN_DIR/ceditor"
    install -m 0644 "$ROOT_DIR/packaging/$EDITOR_DESKTOP_ID.desktop" "$SHARE_DIR/applications/$EDITOR_DESKTOP_ID.desktop"
    install -m 0644 "$ROOT_DIR/packaging/$EDITOR_DESKTOP_ID.svg" "$SHARE_DIR/icons/hicolor/scalable/apps/$EDITOR_DESKTOP_ID.svg"
else
    ln -s cagents "$BIN_DIR/cagents-browserless"
fi
# Opt in when repacking already-qualified executable bytes. Skipping the build
# alone must retain the normal release stripping behavior.
if [ "${CAGENTS_SKIP_STRIP:-0}" != 1 ]; then
    (cd "$BIN_DIR" && strip --strip-unneeded $BINARIES)
fi

# The browser host and, beside it, the CEF runtime exactly as scripts/cef-dist
# prepared and recorded it: one flat directory of plain names and its
# locales/, the layout install.sh accepts. Not the SUID chrome-sandbox, the
# headers, or the marker; CEF's credits go with the other notices.
BROWSER_ELFS=
BROWSER_RUNTIME_BYTES=0
if [ "$VARIANT" = full ]; then
    BROWSER_DIR=$BIN_DIR/browser
    install -d -m 0755 "$BROWSER_DIR" "$BROWSER_DIR/locales"
    install -m 0755 "$BROWSER_BINARY" "$BROWSER_DIR/cagents-browser"
    if [ "${CAGENTS_SKIP_STRIP:-0}" != 1 ]; then
        strip --strip-unneeded "$BROWSER_DIR/cagents-browser"
    fi
    install -m 0644 "$CEF_RUNTIME/CREDITS.html" "$SHARE_DIR/doc/cagents/CEF-CREDITS.html"
    stage_browser_file() {
        case $2 in
            [!A-Za-z0-9]*|*[!A-Za-z0-9._-]*) fail "unsupported CEF runtime file name: $1/$2" ;;
        esac
        [ -f "$CEF_RUNTIME/$1/$2" ] && [ ! -L "$CEF_RUNTIME/$1/$2" ] \
            || fail "the CEF runtime has $1/$2, which is not a regular file"
        [ ! -e "$BROWSER_DIR/$1/$2" ] || fail "the CEF runtime would replace $1/$2"
        install -m 0644 "$CEF_RUNTIME/$1/$2" "$BROWSER_DIR/$1/$2"
    }
    for entry in "$CEF_RUNTIME"/* "$CEF_RUNTIME"/.[!.]* "$CEF_RUNTIME"/..?*; do
        [ -e "$entry" ] || [ -L "$entry" ] || continue
        name=${entry##*/}
        case $name in
            archive.json|chrome-sandbox|CREDITS.html|include) continue ;;
        esac
        if [ "$name" = locales ] && [ -d "$entry" ] && [ ! -L "$entry" ]; then
            for locale in "$entry"/* "$entry"/.[!.]* "$entry"/..?*; do
                [ -e "$locale" ] || [ -L "$locale" ] || continue
                stage_browser_file locales "${locale##*/}"
            done
        else
            stage_browser_file . "$name"
        fi
    done
    for required in libcef.so icudtl.dat v8_context_snapshot.bin resources.pak \
        chrome_100_percent.pak chrome_200_percent.pak locales/en-US.pak; do
        [ -f "$BROWSER_DIR/$required" ] || fail "the CEF runtime has no $required"
    done
    # Every ELF the host loads from here, the host first.
    BROWSER_ELFS=browser/cagents-browser
    for file in "$BROWSER_DIR"/*; do
        [ -f "$file" ] && [ "${file##*/}" != cagents-browser ] || continue
        if [ "$(od -An -tx1 -N4 "$file" | tr -d ' \t\n')" = 7f454c46 ]; then
            BROWSER_ELFS="$BROWSER_ELFS browser/${file##*/}"
        fi
        BROWSER_RUNTIME_BYTES=$((BROWSER_RUNTIME_BYTES + $(wc -c < "$file")))
    done
    for file in "$BROWSER_DIR"/locales/*; do
        BROWSER_RUNTIME_BYTES=$((BROWSER_RUNTIME_BYTES + $(wc -c < "$file")))
    done
fi

# Inspect the exact bytes about to enter both package formats, including
# prebuilt/skip-strip mode. A successful link or a newer linker is not proof
# that bundled HarfBuzz cannot interpose on the system FreeType/HarfBuzz pair.
if [ "$VARIANT" = full ]; then
    UI_DYNAMIC_SYMBOLS=$WORK_DIR/ui-dynamic-symbols
    UI_DYNAMIC_ERRORS=$WORK_DIR/ui-dynamic-errors
    LC_ALL=C readelf --wide --dyn-syms "$BIN_DIR/cagents-ui" \
        > "$UI_DYNAMIC_SYMBOLS" 2> "$UI_DYNAMIC_ERRORS" \
        || fail 'cannot inspect full UI dynamic symbols'
    [ ! -s "$UI_DYNAMIC_ERRORS" ] || fail 'readelf reported invalid full UI dynamic symbols'
    # Separate inspection and parsing: POSIX sh has no pipefail. Require a
    # complete GNU readelf dynamic table so empty/truncated output cannot pass.
    # UND entries are imports, including the required system FT_* functions.
    LC_ALL=C awk '
        BEGIN { rows = 0; tables = 0; headings = 0 }
        /^[[:space:]]*$/ { next }
        /^Symbol table / {
            if (tables++ || NF != 6 || $3 != sprintf("%c.dynsym%c", 39, 39) ||
                $4 != "contains" || $5 !~ /^[0-9]+$/ || $5 == 0 || $6 != "entries:") {
                bad = 1; exit
            }
            expected = $5; next
        }
        /^[[:space:]]*Num:/ {
            if (tables != 1 || headings++ || NF != 8 || $2 != "Value" ||
                $3 != "Size" || $4 != "Type" || $5 != "Bind" ||
                $6 != "Vis" || $7 != "Ndx" || $8 != "Name") {
                bad = 1; exit
            }
            next
        }
        /^[[:space:]]*[0-9]+:/ {
            # readelf names reserved type/binding values, such as C++
            # GNU_UNIQUE objects, as "<OS specific>: 10". Keep them one field.
            gsub(/<(OS|processor) specific>: [0-9]+/, "RESERVED")
            if (tables != 1 || headings != 1 || NF < 7 || NF > 9 ||
                $1 != rows ":" || $2 !~ /^[0-9a-fA-F]+$/ ||
                $3 !~ /^(0x[0-9a-fA-F]+|[0-9]+)$/ ||
                $4 !~ /^[A-Z][A-Z0-9_]*$/ || $5 !~ /^[A-Z][A-Z0-9_]*$/ ||
                $6 !~ /^(DEFAULT|INTERNAL|HIDDEN|PROTECTED)$/ ||
                $7 !~ /^(UND|ABS|COM|[0-9]+)$/ ||
                (NF == 9 && $9 !~ /^\([0-9]+\)$/) ||
                (rows == 0 && (NF != 7 || $2 !~ /^0+$/)) ||
                (NF == 7 && (rows != 0 || $3 != 0 || $4 != "NOTYPE" ||
                    $5 != "LOCAL" || $6 != "DEFAULT" || $7 != "UND"))) {
                bad = 1; exit
            }
            if (NF >= 8 && $7 != "UND" && $8 ~ /^(hb_|FT_)/) {
                print "forbidden bundled font export: " $8 > "/dev/stderr"
                forbidden++
            }
            rows++; next
        }
        { bad = 1; exit }
        END {
            if (bad || tables != 1 || headings != 1 || rows != expected || forbidden)
                exit 1
        }
    ' "$UI_DYNAMIC_SYMBOLS" \
        || fail 'full UI dynamic symbol policy failed (malformed table or bundled hb_/FT_ definitions)'
fi

# A local/native package can be built on newer glibc than the official release
# baseline. Declare the requirements of these exact packaged ELFs, not the
# packager host version or unrelated exported version definitions.
GLIBC_REQUIREMENTS=$WORK_DIR/glibc-requirements
printf '%s\n' 2.35 > "$GLIBC_REQUIREMENTS"
for binary in $BINARIES $BROWSER_ELFS; do
    VERSION_INFO=$WORK_DIR/$(printf '%s' "$binary" | tr / -)-version-info
    VERSION_ERRORS=$VERSION_INFO-errors
    LC_ALL=C readelf --wide --version-info "$BIN_DIR/$binary" \
        > "$VERSION_INFO" 2> "$VERSION_ERRORS" \
        || fail "cannot inspect glibc requirements for $binary"
    [ ! -s "$VERSION_ERRORS" ] || fail "readelf reported invalid version information for $binary"
    # Keep inspection and parsing separate: POSIX sh has no pipefail, so a
    # successful parser must never hide a failed readelf invocation.
    LC_ALL=C awk '
        /^Version needs section / { needs++; in_needs = 1; next }
        /^Version .* section / { in_needs = 0; next }
        in_needs && /Name:/ {
            if (NF != 7 || $1 !~ /^0x[0-9a-fA-F]+:$/ || $2 != "Name:" ||
                $4 != "Flags:" || $6 != "Version:" || $7 !~ /^[0-9]+$/) {
                bad = 1; exit
            }
            if ($3 ~ /^GLIBC_/) {
                if ($3 !~ /^GLIBC_(0|[1-9][0-9]*)(\.(0|[1-9][0-9]*))+$/) {
                    bad = 1; exit
                }
                print substr($3, 7)
                glibc++
            }
        }
        END { if (bad || needs != 1 || !glibc) exit 1 }
    ' "$VERSION_INFO" >> "$GLIBC_REQUIREMENTS" \
        || fail "missing or malformed required glibc versions for $binary"
done
LC_ALL=C sort -Vu "$GLIBC_REQUIREMENTS" > "$WORK_DIR/glibc-sorted" \
    || fail 'cannot sort required glibc versions'
GLIBC_MINIMUM=$(sed -n '$p' "$WORK_DIR/glibc-sorted") \
    || fail 'cannot select required glibc version'
[ -n "$GLIBC_MINIMUM" ] || fail 'no minimum glibc version was determined'

# The browser tree loads from the system only what its ELFs name as NEEDED
# and do not find beside them. Each such library maps to the Debian package
# that ships it (Ubuntu 22.04's name; 24.04's renamed packages provide it).
# An unmapped library fails rather than shipping an unmet dependency, and an
# entry no ELF needs any more fails rather than requiring a stale package.
BROWSER_PACKAGES=
if [ -n "$BROWSER_ELFS" ]; then
    BROWSER_NEEDED=$WORK_DIR/browser-needed
    : > "$BROWSER_NEEDED"
    for binary in $BROWSER_ELFS; do
        DYNAMIC=$WORK_DIR/$(printf '%s' "$binary" | tr / -)-dynamic
        LC_ALL=C readelf --wide --dynamic "$BIN_DIR/$binary" > "$DYNAMIC" 2> "$DYNAMIC-errors" \
            || fail "cannot inspect the dynamic section of $binary"
        [ ! -s "$DYNAMIC-errors" ] || fail "readelf reported an invalid dynamic section in $binary"
        # The host must find libcef and its resources only beside itself; a
        # library CEF ships may name its own directory and nothing else.
        is_host=0
        if [ "$binary" = browser/cagents-browser ]; then is_host=1; fi
        LC_ALL=C awk -v host="$is_host" '
            /^Dynamic section at offset / { sections++; next }
            $2 == "(RPATH)" { bad = 1 }
            $2 == "(RUNPATH)" {
                if ($0 !~ /Library runpath: \[\$ORIGIN\]$/) bad = 1
                runpath++
            }
            $2 == "(NEEDED)" {
                if ($0 !~ /Shared library: \[[A-Za-z0-9][A-Za-z0-9._+-]*\]$/) { bad = 1; next }
                soname = $0
                sub(/.*Shared library: \[/, "", soname)
                sub(/\]$/, "", soname)
                print soname
                needed++
            }
            END { if (bad || sections != 1 || !needed || runpath > 1 || (host && runpath != 1)) exit 1 }
        ' "$DYNAMIC" >> "$BROWSER_NEEDED" || {
            # A development build of the host finds libcef through the CEF
            # distribution's path; a prebuilt one must be built for release.
            [ "$binary" != browser/cagents-browser ] \
                || fail "the browser host needs a RUNPATH of exactly \$ORIGIN, no RPATH and readable NEEDED libraries; build it with CAGENTS_CEF_RUNPATH=origin"
            fail "$binary has an unexpected RUNPATH, an RPATH, or no readable NEEDED libraries"
        }
    done
    ls -A "$BIN_DIR/browser" > "$WORK_DIR/browser-shipped" || fail 'cannot list the browser tree'
    LC_ALL=C awk '
        FILENAME == ARGV[1] { shipped[$0] = 1; next }
        FILENAME == ARGV[2] { if (!($0 in shipped)) needed[$0] = 1; next }
        /^[[:space:]]*(#|$)/ { next }
        {
            if (NF != 2 || $1 !~ /^[A-Za-z0-9][A-Za-z0-9._+-]*$/ ||
                $2 !~ /^[a-z0-9][a-z0-9+.-]+$/ || ($1 in package)) {
                print "malformed or repeated entry: " $0 > "/dev/stderr"; bad = 1; next
            }
            package[$1] = $2
        }
        END {
            for (soname in needed) {
                if (soname in package) wanted[package[soname]] = 1
                else { print "no package for " soname > "/dev/stderr"; bad = 1 }
            }
            for (soname in package) if (!(soname in needed)) {
                print "no browser ELF needs " soname > "/dev/stderr"; bad = 1
            }
            if (bad) exit 1
            for (name in wanted) print name
        }
    ' "$WORK_DIR/browser-shipped" "$BROWSER_NEEDED" "$BROWSER_DEPENDS" > "$WORK_DIR/browser-packages" \
        || fail "the browser libraries and $BROWSER_DEPENDS disagree; map each library its ELFs need"
    BROWSER_PACKAGES=$(LC_ALL=C sort "$WORK_DIR/browser-packages") \
        || fail 'cannot sort the browser packages'
    [ -n "$BROWSER_PACKAGES" ] || fail 'the browser tree needs no system packages'
fi

sed \
    -e "s/^Name=cagents\$/Name=$PACKAGE_NAME/" \
    -e "s/^Exec=cagents ui\$/Exec=$COMMAND_NAME ui/" \
    -e "s/^TryExec=cagents\$/TryExec=$COMMAND_NAME/" \
    -e "s/^Icon=dev\\.cagents\\.Cagents\$/Icon=$DESKTOP_ID/" \
    -e "s/^StartupWMClass=dev\\.cagents\\.Cagents\$/StartupWMClass=$DESKTOP_ID/" \
    "$ROOT_DIR/packaging/dev.cagents.Cagents.desktop" \
    > "$SHARE_DIR/applications/$DESKTOP_ID.desktop"
sed \
    -e "s/^Exec=cagents /Exec=$COMMAND_NAME /" \
    -e "s/^TryExec=cagents\$/TryExec=$COMMAND_NAME/" \
    "$ROOT_DIR/packaging/dev.cagents.Cagents.Daemon.desktop" \
    > "$SHARE_DIR/autostart/$DESKTOP_ID.Daemon.desktop"
install -m 0644 "$ROOT_DIR/packaging/dev.cagents.Cagents.svg" "$SHARE_DIR/icons/hicolor/scalable/apps/$DESKTOP_ID.svg"
install -m 0644 "$ROOT_DIR/packaging/dev.cagents.Cagents.png" "$SHARE_DIR/icons/hicolor/128x128/apps/$DESKTOP_ID.png"
sed \
    -e "s/dev\\.cagents\\.Cagents/$DESKTOP_ID/g" \
    -e "s|<name>cagents</name>|<name>$PACKAGE_NAME</name>|" \
    -e "s|<binary>cagents</binary>|<binary>$COMMAND_NAME</binary>|" \
    "$ROOT_DIR/packaging/dev.cagents.Cagents.metainfo.xml" \
    > "$SHARE_DIR/metainfo/$DESKTOP_ID.metainfo.xml"
install -m 0644 "$ROOT_DIR/LICENSE" "$SHARE_DIR/doc/cagents/LICENSE"
install -m 0644 "$ROOT_DIR/packaging/THIRD-PARTY-NOTICES" "$SHARE_DIR/doc/cagents/THIRD-PARTY-NOTICES"


install -d -m 0755 "$DIST_DIR"
OUTPUT_STAGE=$(mktemp -d -- "$DIST_DIR/.package-output.XXXXXX")
# Build the complete variant privately on the destination filesystem. Put
# the manifest in place after the finished files it describes.
publish_outputs() {
    for asset do
        mv -fT -- "$OUTPUT_STAGE/$asset" "$DIST_DIR/$asset"
    done
}
PACKAGE_STARTED=$(date +%s)
"$SCRIPT_DIR/package-portable-linux" "$WORK_DIR" "$TOP_LEVEL" "$OUTPUT_STAGE/$ARCHIVE_NAME" \
    "$SOURCE_DATE_EPOCH" "$GZIP_LEVEL"

if [ "$ARCHIVE_ONLY" = 1 ]; then
    (
        cd "$OUTPUT_STAGE"
        sha256sum "$ARCHIVE_NAME" > "$CHECKSUM_NAME"
    )
    publish_outputs "$ARCHIVE_NAME" "$CHECKSUM_NAME"
    printf 'Created %s archive:\n  %s\n  %s\n' \
        "$VARIANT" "$DIST_DIR/$ARCHIVE_NAME" "$DIST_DIR/$CHECKSUM_NAME"
    exit 0
fi

DEB_ROOT=$WORK_DIR/deb
install -d -m 0755 \
    "$DEB_ROOT/DEBIAN" \
    "$DEB_ROOT/etc/xdg/autostart" \
    "$DEB_ROOT/usr/bin" \
    "$DEB_ROOT/usr/libexec/$PACKAGE_NAME" \
    "$DEB_ROOT/usr/share/applications" \
    "$DEB_ROOT/usr/share/icons/hicolor/scalable/apps" \
    "$DEB_ROOT/usr/share/icons/hicolor/128x128/apps" \
    "$DEB_ROOT/usr/share/metainfo" \
    "$DEB_ROOT/usr/share/doc/$PACKAGE_NAME"
for binary in $BINARIES; do
    install -m 0755 "$BIN_DIR/$binary" "$DEB_ROOT/usr/libexec/$PACKAGE_NAME/$binary"
done
install -m 0644 "$BIN_DIR/.cagents-ui-lease-v1" "$DEB_ROOT/usr/libexec/$PACKAGE_NAME/.cagents-ui-lease-v1"
if [ -n "$BROWSER_ELFS" ]; then
    # The same tree, beside the UI that starts the host.
    cp -R -- "$BIN_DIR/browser" "$DEB_ROOT/usr/libexec/$PACKAGE_NAME/browser"
    find "$DEB_ROOT/usr/libexec/$PACKAGE_NAME/browser" -type d -exec chmod 0755 {} +
    find "$DEB_ROOT/usr/libexec/$PACKAGE_NAME/browser" -type f -exec chmod 0644 {} +
    chmod 0755 "$DEB_ROOT/usr/libexec/$PACKAGE_NAME/browser/cagents-browser"
    install -m 0644 "$SHARE_DIR/doc/cagents/CEF-CREDITS.html" "$DEB_ROOT/usr/share/doc/$PACKAGE_NAME/CEF-CREDITS.html"
    # Ubuntu 23.10+ restricts unprivileged user namespaces unless a profile
    # grants them. Keep the profile in /usr/share so postinst installs it into
    # /etc/apparmor.d only where AppArmor 4+ can parse it.
    install -d -m 0755 "$DEB_ROOT/usr/share/$PACKAGE_NAME/apparmor"
    install -m 0644 "$ROOT_DIR/packaging/apparmor/cagents-browser" \
        "$DEB_ROOT/usr/share/$PACKAGE_NAME/apparmor/cagents-browser"
fi
DAEMON_DIGEST=$(sha256sum "$DEB_ROOT/usr/libexec/$PACKAGE_NAME/cagentsd")
DAEMON_DIGEST=${DAEMON_DIGEST%% *}
printf '%s %s\n' "$PROTOCOL_VERSION" "$DAEMON_DIGEST" > "$DEB_ROOT/usr/libexec/$PACKAGE_NAME/.cagents-daemon-protocol"
chmod 0644 "$DEB_ROOT/usr/libexec/$PACKAGE_NAME/.cagents-daemon-protocol"
ln -s "../libexec/$PACKAGE_NAME/cagents" "$DEB_ROOT/usr/bin/$COMMAND_NAME"
if [ "$VARIANT" = full ]; then
    ln -s "../libexec/$PACKAGE_NAME/ceditor" "$DEB_ROOT/usr/bin/ceditor"
    sed 's|^Exec=ceditor |Exec=/usr/bin/ceditor |' "$SHARE_DIR/applications/$EDITOR_DESKTOP_ID.desktop" \
        > "$DEB_ROOT/usr/share/applications/$EDITOR_DESKTOP_ID.desktop"
    chmod 0644 "$DEB_ROOT/usr/share/applications/$EDITOR_DESKTOP_ID.desktop"
    install -m 0644 "$SHARE_DIR/icons/hicolor/scalable/apps/$EDITOR_DESKTOP_ID.svg" \
        "$DEB_ROOT/usr/share/icons/hicolor/scalable/apps/$EDITOR_DESKTOP_ID.svg"
fi
sed \
    -e "s|^Exec=.*|Exec=/usr/bin/$COMMAND_NAME ui|" \
    -e "s|^TryExec=.*|TryExec=/usr/bin/$COMMAND_NAME|" \
    "$SHARE_DIR/applications/$DESKTOP_ID.desktop" \
    > "$DEB_ROOT/usr/share/applications/$DESKTOP_ID.desktop"
chmod 0644 "$DEB_ROOT/usr/share/applications/$DESKTOP_ID.desktop"
sed \
    -e "s|^Exec=.*|Exec=/usr/bin/$COMMAND_NAME daemon start|" \
    -e "s|^TryExec=.*|TryExec=/usr/bin/$COMMAND_NAME|" \
    "$SHARE_DIR/autostart/$DESKTOP_ID.Daemon.desktop" \
    > "$DEB_ROOT/etc/xdg/autostart/$DESKTOP_ID.Daemon.desktop"
chmod 0644 "$DEB_ROOT/etc/xdg/autostart/$DESKTOP_ID.Daemon.desktop"
install -m 0644 "$SHARE_DIR/icons/hicolor/scalable/apps/$DESKTOP_ID.svg" "$DEB_ROOT/usr/share/icons/hicolor/scalable/apps/$DESKTOP_ID.svg"
install -m 0644 "$SHARE_DIR/icons/hicolor/128x128/apps/$DESKTOP_ID.png" "$DEB_ROOT/usr/share/icons/hicolor/128x128/apps/$DESKTOP_ID.png"
install -m 0644 "$SHARE_DIR/metainfo/$DESKTOP_ID.metainfo.xml" "$DEB_ROOT/usr/share/metainfo/$DESKTOP_ID.metainfo.xml"
# Debian keeps a package's copyright and license notices in this one file.
{
    cat "$SHARE_DIR/doc/cagents/LICENSE"
    printf '\n'
    cat "$SHARE_DIR/doc/cagents/THIRD-PARTY-NOTICES"
} > "$DEB_ROOT/usr/share/doc/$PACKAGE_NAME/copyright"
chmod 0644 "$DEB_ROOT/usr/share/doc/$PACKAGE_NAME/copyright"

DEPENDS="ca-certificates, tzdata, curl, git (>= 2.36), libsecret-tools, libc6 (>= $GLIBC_MINIMUM), libfontconfig1, libfreetype6, libgcc-s1, libstdc++6, libwayland-client0, libxkbcommon0, libasound2, zlib1g$EXTRA_DEPENDS"
for package in $BROWSER_PACKAGES; do
    case ", $DEPENDS," in
        *", $package,"*|*", $package ("*) ;;
        *) DEPENDS="$DEPENDS, $package" ;;
    esac
done
cat > "$DEB_ROOT/DEBIAN/control" <<EOF
Package: $PACKAGE_NAME
Version: $VERSION
Architecture: $DEB_ARCH
Maintainer: cagents contributors <maintainers@cagents.dev>
Depends: $DEPENDS
Recommends: gh
Section: devel
Priority: optional
Description: $PACKAGE_SUMMARY
$PACKAGE_DESCRIPTION
EOF
for phase in preinst prerm; do
    case $phase in preinst) mode=upgrade ;; prerm) mode=remove ;; esac
    sed \
        -e "s|@MODE@|$mode|g" \
        -e "s|@PACKAGE_NAME@|$PACKAGE_NAME|g" \
        -e "s|@OTHER_PACKAGE@|$OTHER_PACKAGE|g" \
        -e "s|@PROTOCOL_VERSION@|$PROTOCOL_VERSION|g" \
        "$ROOT_DIR/packaging/cagents-package-lifecycle" > "$DEB_ROOT/DEBIAN/$phase"
    chmod 0755 "$DEB_ROOT/DEBIAN/$phase"
done
if [ -n "$BROWSER_ELFS" ]; then
    for phase in postinst postrm; do
        sed "s|@MODE@|$phase|g" "$ROOT_DIR/packaging/apparmor/maintainer-script" \
            > "$DEB_ROOT/DEBIAN/$phase"
        chmod 0755 "$DEB_ROOT/DEBIAN/$phase"
    done
fi
find "$DEB_ROOT" -exec touch -h -d "@$SOURCE_DATE_EPOCH" {} +

SOURCE_DATE_EPOCH=$SOURCE_DATE_EPOCH dpkg-deb --root-owner-group --build "$DEB_ROOT" "$OUTPUT_STAGE/$DEB_NAME"
printf '%s archive and Debian package took %ss\n' "$VARIANT" "$(($(date +%s) - PACKAGE_STARTED))"

INSTALLED_BYTES=0
for binary in $BINARIES ${BROWSER_ELFS:+browser/cagents-browser}; do
    binary_bytes=$(wc -c < "$BIN_DIR/$binary")
    INSTALLED_BYTES=$((INSTALLED_BYTES + binary_bytes))
done
ARCHIVE_BYTES=$(wc -c < "$OUTPUT_STAGE/$ARCHIVE_NAME")
DEB_BYTES=$(wc -c < "$OUTPUT_STAGE/$DEB_NAME")
cat > "$OUTPUT_STAGE/$SIZE_NAME" <<EOF
variant=$VARIANT
target=$RELEASE_TARGET
resolved_package_ids=$RESOLVED_PACKAGE_IDS
build_seconds=$BUILD_SECONDS
editor_build_seconds=$EDITOR_BUILD_SECONDS
browser_build_seconds=$BROWSER_BUILD_SECONDS
installed_binary_bytes=$INSTALLED_BYTES
browser_runtime_bytes=$BROWSER_RUNTIME_BYTES
portable_archive_bytes=$ARCHIVE_BYTES
debian_package_bytes=$DEB_BYTES
EOF
touch -d "@$SOURCE_DATE_EPOCH" "$OUTPUT_STAGE/$SIZE_NAME"

if [ "$VARIANT" = full ]; then
    install -m 0755 "$ROOT_DIR/install.sh" "$OUTPUT_STAGE/install.sh"
    touch -d "@$SOURCE_DATE_EPOCH" "$OUTPUT_STAGE/install.sh"
    (
        cd "$OUTPUT_STAGE"
        sha256sum "$ARCHIVE_NAME" "$DEB_NAME" "$SIZE_NAME" install.sh > "$CHECKSUM_NAME"
    )
    publish_outputs "$ARCHIVE_NAME" "$DEB_NAME" "$SIZE_NAME" install.sh "$CHECKSUM_NAME"
    printf 'Created %s package:\n  %s\n  %s\n  %s\n  %s\n  %s\n' \
        "$VARIANT" \
        "$DIST_DIR/$ARCHIVE_NAME" \
        "$DIST_DIR/$DEB_NAME" \
        "$DIST_DIR/$SIZE_NAME" \
        "$DIST_DIR/$CHECKSUM_NAME" \
        "$DIST_DIR/install.sh"
else
    (
        cd "$OUTPUT_STAGE"
        sha256sum "$ARCHIVE_NAME" "$DEB_NAME" "$SIZE_NAME" > "$CHECKSUM_NAME"
    )
    publish_outputs "$ARCHIVE_NAME" "$DEB_NAME" "$SIZE_NAME" "$CHECKSUM_NAME"
    printf 'Created %s package:\n  %s\n  %s\n  %s\n  %s\n' \
        "$VARIANT" \
        "$DIST_DIR/$ARCHIVE_NAME" \
        "$DIST_DIR/$DEB_NAME" \
        "$DIST_DIR/$SIZE_NAME" \
        "$DIST_DIR/$CHECKSUM_NAME"
fi
printf 'Measurements (%s): %s resolved package IDs; build %s seconds; installed binaries %s bytes; browser runtime %s bytes; archive %s bytes; deb %s bytes\n' \
    "$VARIANT" "$RESOLVED_PACKAGE_IDS" "$BUILD_SECONDS" "$INSTALLED_BYTES" "$BROWSER_RUNTIME_BYTES" "$ARCHIVE_BYTES" "$DEB_BYTES"
