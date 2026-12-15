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
            ceditor) [ "$VARIANT" = full ] || fail '--only ceditor requires --variant full' ;;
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

for command in awk cargo date gzip install mktemp mv readelf sed sha256sum sort strip tar touch wc; do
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
if [ -n "$PACKAGE_STAGE" ]; then
    CLI_BINARY=$PACKAGE_STAGE/cagents
    HOST_BINARY=$PACKAGE_STAGE/cagentsd
    UI_BINARY=$PACKAGE_STAGE/cagents-ui
    DICTATE_BINARY=$PACKAGE_STAGE/cagents-dictate
    if [ "$VARIANT" = full ]; then
        EDITOR_BINARY=$PACKAGE_STAGE/ceditor
        EDITOR_BUILD_SECONDS=$(cat "$PACKAGE_STAGE/editor-build-seconds")
        case $EDITOR_BUILD_SECONDS in
            ''|*[!0-9]*) fail 'invalid staged editor build time' ;;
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
    BUILD_FINISHED=$(date +%s)
    BUILD_SECONDS=$((BUILD_FINISHED - BUILD_STARTED))
else
    # Explicit prebuilt mode retains its native release layout.
    CLI_BINARY=$TARGET_DIR/$PROFILE/cagents
    HOST_BINARY=$TARGET_DIR/$PROFILE/cagentsd
    UI_BINARY=$TARGET_DIR/$PROFILE/cagents-ui
    DICTATE_BINARY=$TARGET_DIR/$PROFILE/cagents-dictate
    EDITOR_BINARY=$TARGET_DIR/$PROFILE/ceditor
    if [ "$VARIANT" = full ]; then
        EDITOR_BUILD_SECONDS=skipped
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
                --features cagents-ui/integrated-browser,cagents-dictate/engine \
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
for binary in $BINARIES; do
    VERSION_INFO=$WORK_DIR/$binary-version-info
    VERSION_ERRORS=$WORK_DIR/$binary-version-errors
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

cat > "$DEB_ROOT/DEBIAN/control" <<EOF
Package: $PACKAGE_NAME
Version: $VERSION
Architecture: $DEB_ARCH
Maintainer: cagents contributors <maintainers@cagents.dev>
Depends: ca-certificates, tzdata, curl, git (>= 2.36), libsecret-tools, libc6 (>= $GLIBC_MINIMUM), libfontconfig1, libfreetype6, libgcc-s1, libstdc++6, libwayland-client0, libxkbcommon0, libasound2, zlib1g$EXTRA_DEPENDS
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
find "$DEB_ROOT" -exec touch -h -d "@$SOURCE_DATE_EPOCH" {} +

SOURCE_DATE_EPOCH=$SOURCE_DATE_EPOCH dpkg-deb --root-owner-group --build "$DEB_ROOT" "$OUTPUT_STAGE/$DEB_NAME"
printf '%s archive and Debian package took %ss\n' "$VARIANT" "$(($(date +%s) - PACKAGE_STARTED))"

INSTALLED_BYTES=0
for binary in $BINARIES; do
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
installed_binary_bytes=$INSTALLED_BYTES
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
printf 'Measurements (%s): %s resolved package IDs; build %s seconds; installed binaries %s bytes; archive %s bytes; deb %s bytes\n' \
    "$VARIANT" "$RESOLVED_PACKAGE_IDS" "$BUILD_SECONDS" "$INSTALLED_BYTES" "$ARCHIVE_BYTES" "$DEB_BYTES"
