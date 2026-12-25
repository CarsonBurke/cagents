#!/bin/sh
set -eu

unset CAGENTS_INSTALL_CANDIDATE_DAEMON

# Recovery carries high descriptors that POSIX-only shells cannot close. Move
# that transport into Bash before running any utility; ordinary installs retain
# the portable sh path. The recovery worker must preflight this capability before
# asking its source to shut down.
if [ -n "${CAGENTS_UPDATE_RECOVERY_FD:-}" ]; then
    if [ "$CAGENTS_UPDATE_RECOVERY_FD" != 193 ]; then
        printf '%s\n' 'cagents-install: invalid update recovery descriptor' >&2
        exit 1
    fi
    if [ "${CAGENTS_DAEMON_LEASE_FD:-}" != 3 ] \
        || [ -z "${CAGENTS_UI_UPDATE_GUARD_FD:-}" ]; then
        printf '%s\n' 'cagents-install: update recovery requires the update worker'\''s background service lease and launch fence; keep the checkpoint and use the staged update worker' >&2
        exit 1
    fi
    # Compare the running interpreter itself; an exported BASH_VERSION can be
    # stale or supplied by a different shell.
    if ! [ /proc/$$/exe -ef /bin/bash ]; then
        if [ ! -x /bin/bash ]; then
            printf '%s\n' 'cagents-install: update recovery requires /bin/bash; keep the checkpoint and use the staged recovery build' >&2
            exit 1
        fi
        unset BASH_ENV ENV
        exec /bin/bash --noprofile --norc --posix "$0" "$@"
    fi
fi

installer_drop_recovery() {
    if [ "${CAGENTS_UPDATE_RECOVERY_FD:-}" = 193 ]; then
        # eval keeps this function parseable by ordinary POSIX sh. Recovery's
        # Bash bootstrap above owns these reserved slots, including the legacy
        # read fence; archive descriptors 190..192 are separate transport.
        eval 'exec 189<&- 193<&- 194<&- 195<&- 196<&-'
    fi
    unset CAGENTS_UPDATE_RECOVERY_FD
}

# Only explicit candidate lease validation, store maintenance and daemon start
# receive the ordinary daemon lease. Recovery authority reaches only the exact
# candidate daemon start, never probes, maintenance, or an older coordinator.
installer_lease_tool() (
    installer_drop_recovery
    exec "$@"
)
installer_tool() (
    if [ "${CAGENTS_DAEMON_LEASE_FD:-}" = 3 ]; then
        exec 3<&-
    fi
    unset CAGENTS_DAEMON_LEASE_FD
    installer_drop_recovery
    exec "$@"
)
installer_start_candidate() (
    if [ "$#" -gt 0 ]; then
        start_cli=$1
    elif [ "${CAGENTS_UPDATE_RECOVERY_FD:-}" = 193 ] \
        || [ "${CAGENTS_DAEMON_LEASE_FD:-}" = 3 ]; then
        # Only the extracted target may receive the release worker's handoff.
        start_cli=$NEW_VERSION_DIR/bin/cagents
    else
        start_cli=$PREFIX/current/bin/cagents
    fi
    # Probe and execute the same CLI. A saved installer can start an older
    # release whose CLI and daemon do not strip this marker from child jobs.
    start_cli=$(installer_tool readlink -f -- "$start_cli") || exit 1
    [ "$start_cli" -ef "$NEW_VERSION_DIR/bin/cagents" ] \
        || fail 'the selected version changed before candidate startup'
    if [ "${CAGENTS_DAEMON_LEASE_FD:-}" != 3 ]; then
        if start_help=$(installer_tool "$start_cli" daemon start --help 2>/dev/null); then
            case "$start_help" in
                *'Installer handoff: CAGENTS_INSTALL_CANDIDATE_DAEMON'*)
                    export CAGENTS_INSTALL_CANDIDATE_DAEMON="$NEW_VERSION_DIR/bin/cagentsd" ;;
            esac
        else
            printf '%s: the check for how to start the background service failed (exit %s). Starting without the optional workspace marker.\n' \
                "$PROGRAM" "$?" >&2
        fi
    fi
    exec "$start_cli" daemon start
)
if [ "${CAGENTS_DAEMON_LEASE_FD:-}" = 3 ] \
    || [ "${CAGENTS_UPDATE_RECOVERY_FD:-}" = 193 ]; then
    # Noninteractive Bash expands these aliases only in POSIX mode. Other
    # POSIX shells already expand them and may not offer the posix option.
    if (set -o posix) 2>/dev/null; then set -o posix; fi
    # Preserve command -v detection for optional and missing tools. Aliases
    # apply inside functions and command substitutions too.
    for installer_utility in awk cat chmod cp curl df find flock getconf gh \
        gtk-update-icon-cache head id ln mkdir mktemp mv od readlink rm rmdir sed \
        sha256sum shasum sleep sort sync tar tr uname update-desktop-database; do
        if command -v "$installer_utility" >/dev/null 2>&1; then
            alias "$installer_utility=installer_tool $installer_utility"
        fi
    done
fi

PROGRAM=cagents-install
DEFAULT_REPOSITORY='<OWNER>/<REPO>'

usage() {
    cat <<'EOF'
Usage: install.sh [OPTIONS]

Install the cagents Linux x86_64 release for the current user.
An older cagents that is running is updated: its windows close and open again, and
your chats and terminals go on.

Options:
  --version VERSION  Install a release version (default: latest v* release)
  --prefix PATH      Installation root (default: $XDG_DATA_HOME/cagents-install)
  --stage-only       Publish a verified update without changing running windows or the
                     background service
  --select VERSION   With --stage-only, serve an installed version instead of this release;
                     selecting the running version withdraws a staged update
  --restart-daemon   Save the chats and terminals that support it and replace the running
                     background service
  --require-empty-daemon  With --restart-daemon, refuse to interrupt open chats and terminals
  --relaunch-agents  With --restart-daemon, relaunch non-resumable agents into their resume picker
  --no-relaunch-agents  With --restart-daemon, refuse while agents are non-resumable
                     (without either, the installed CLI follows its Settings)
  --set-aside-interrupted-update  Set aside an earlier update that was interrupted
                     and go on, without asking; also one that the new
                     version would finish itself; refuses while an agent
                     that the new version can't take over may still be running;
                     to end the background service of such an update after a
                     restart, the installer still asks in a terminal
  --ignore-running-agents  With --set-aside-interrupted-update, after a restart of this
                     computer, also go on past programs that may be agents, and
                     when the check for running agents fails
  --uninstall        Remove program files while preserving user data
  --purge            Uninstall and also remove cagents user data
  --help             Show this help

Environment:
  CAGENTS_REPOSITORY  GitHub OWNER/REPO used for downloads
  CAGENTS_ARCHIVE     Local release archive (requires or infers --version)
  CAGENTS_CHECKSUMS   Local SHA256SUMS manifest
EOF
}

fail() {
    printf '%s: %s\n' "$PROGRAM" "$*" >&2
    exit 1
}

VERSION=
PREFIX=
UNINSTALL=0
PURGE=0
RESTART_DAEMON=0
STAGE_ONLY=0
STAGE_FOR_UPGRADE=0
SELECT_VERSION=
REQUIRE_EMPTY_DAEMON=0
RELAUNCH_AGENTS=
PREPARE_CANDIDATE=
PREPARED_CANDIDATE=
APPIMAGE_CURRENT=
SET_ASIDE_UPDATE=0
IGNORE_RUNNING_AGENTS=0

while [ "$#" -gt 0 ]; do
    case $1 in
        --version)
            [ "$#" -ge 2 ] || fail '--version requires a value'
            VERSION=$2
            shift 2
            ;;
        --prefix)
            [ "$#" -ge 2 ] || fail '--prefix requires a path'
            PREFIX=$2
            shift 2
            ;;
        --stage-only)
            STAGE_ONLY=1
            shift
            ;;
        --stage-for-upgrade)
            STAGE_ONLY=1
            STAGE_FOR_UPGRADE=1
            shift
            ;;
        --appimage-current)
            [ "$#" -ge 2 ] && [ -n "$2" ] || fail '--appimage-current requires the current target'
            APPIMAGE_CURRENT=$2
            shift 2
            ;;
        --prepare-candidate|--prepared-candidate)
            [ "$#" -ge 2 ] || fail "$1 requires a job UUID"
            [ -n "$2" ] || fail "$1 requires a job UUID"
            if [ "$1" = --prepare-candidate ]; then PREPARE_CANDIDATE=$2; else PREPARED_CANDIDATE=$2; fi
            shift 2
            ;;
        --supports-prepared-candidate)
            [ "$#" -eq 1 ] || fail '--supports-prepared-candidate takes no arguments'
            exit 0
            ;;
        --select)
            [ "$#" -ge 2 ] && [ -n "$2" ] || fail '--select requires a version'
            SELECT_VERSION=$2
            shift 2
            ;;
        --restart-daemon)
            RESTART_DAEMON=1
            shift
            ;;
        --relaunch-agents)
            RELAUNCH_AGENTS=1
            shift
            ;;
        --no-relaunch-agents)
            RELAUNCH_AGENTS=0
            shift
            ;;
        --require-empty-daemon)
            REQUIRE_EMPTY_DAEMON=1
            shift
            ;;
        --set-aside-interrupted-update)
            SET_ASIDE_UPDATE=1
            shift
            ;;
        --ignore-running-agents)
            IGNORE_RUNNING_AGENTS=1
            shift
            ;;
        --uninstall)
            UNINSTALL=1
            shift
            ;;
        --purge)
            UNINSTALL=1
            PURGE=1
            shift
            ;;
        --help|-h)
            usage
            exit 0
            ;;
        *)
            fail "unknown option: $1"
            ;;
    esac
done

valid_candidate_job() {
    printf '%s\n' "$1" | LC_ALL=C awk -F- '
        NR != 1 || NF != 5 || length($1) != 8 || length($2) != 4 || length($3) != 4 ||
        length($4) != 4 || length($5) != 12 { exit 1 }
        { for (i = 1; i <= NF; i++) if ($i !~ /^[0-9a-f]+$/) exit 1 }
    '
}
if [ -n "$PREPARE_CANDIDATE$PREPARED_CANDIDATE" ]; then
    [ -z "$PREPARE_CANDIDATE" ] || [ -z "$PREPARED_CANDIDATE" ] \
        || fail 'candidate preparation and reuse cannot be combined'
    [ "$STAGE_ONLY" -eq 0 ] && [ "$UNINSTALL" -eq 0 ] \
        || fail 'private candidate preparation cannot be combined with staging or removal'
    candidate_job=${PREPARE_CANDIDATE:-$PREPARED_CANDIDATE}
    valid_candidate_job "$candidate_job" || fail 'candidate preparation requires a canonical job UUID'
    [ -n "${CAGENTS_UI_UPDATE_GUARD_FD:-}" ] \
        || fail 'private candidate preparation requires the worker application update fence'
fi

if [ "${CAGENTS_AGENT_AUTHORITY+x}" = x ]; then
    fail 'installing and removing cagents require your own terminal; chats and terminals in cagents cannot do it. A person must run this command from a system terminal outside cagents.'
fi

if [ "$STAGE_ONLY" -eq 1 ]; then
    [ "$RESTART_DAEMON" -eq 0 ] && [ "$UNINSTALL" -eq 0 ] \
        && [ "$REQUIRE_EMPTY_DAEMON" -eq 0 ] && [ -z "$RELAUNCH_AGENTS" ] \
        || fail '--stage-only cannot be combined with restart, relaunch, uninstall or purge options'
fi
if [ -n "$APPIMAGE_CURRENT" ]; then
    [ "$STAGE_ONLY" -eq 1 ] && [ "$STAGE_FOR_UPGRADE" -eq 0 ] && [ -z "$SELECT_VERSION" ] \
        && [ -n "${CAGENTS_ARCHIVE:-}" ] && [ -n "${CAGENTS_CHECKSUMS:-}" ] \
        || fail '--appimage-current requires a local archive, checksums and --stage-only'
    case $APPIMAGE_CURRENT in
        -) ;;
        versions/[0-9]*)
            case ${APPIMAGE_CURRENT#versions/} in
                *..*|*[!0-9A-Za-z.+~-]*) fail 'unsafe AppImage source version' ;;
            esac ;;
        *) fail 'unsafe AppImage current target' ;;
    esac
fi

[ -z "$RELAUNCH_AGENTS" ] || [ "$RESTART_DAEMON" -eq 1 ] \
    || fail '--relaunch-agents and --no-relaunch-agents require --restart-daemon'
if [ -n "$SELECT_VERSION" ]; then
    # Selection never closes windows or touches the daemon. Requiring the
    # option that promises this keeps the effect explicit at the call site.
    [ "$STAGE_ONLY" -eq 1 ] || fail '--select requires --stage-only'
    [ "$STAGE_FOR_UPGRADE" -eq 0 ] || fail '--select cannot be combined with --stage-for-upgrade'
    case $SELECT_VERSION in
        v*) SELECT_VERSION=${SELECT_VERSION#v} ;;
    esac
    case $SELECT_VERSION in
        ''|[!0-9]*|*..*|*[!0-9A-Za-z.+~-]*) fail "unsafe selected version: $SELECT_VERSION" ;;
    esac
fi
[ "$REQUIRE_EMPTY_DAEMON" -eq 0 ] || [ "$RESTART_DAEMON" -eq 1 ] \
    || fail '--require-empty-daemon requires --restart-daemon'

[ "$SET_ASIDE_UPDATE" -eq 0 ] || { [ "$STAGE_ONLY" -eq 0 ] && [ "$UNINSTALL" -eq 0 ]; } \
    || fail '--set-aside-interrupted-update cannot be combined with staging or removal'
[ "$IGNORE_RUNNING_AGENTS" -eq 0 ] || [ "$SET_ASIDE_UPDATE" -eq 1 ] \
    || fail '--ignore-running-agents requires --set-aside-interrupted-update'

[ "$RESTART_DAEMON" -eq 0 ] || [ "$UNINSTALL" -eq 0 ] \
    || fail '--restart-daemon cannot be combined with --uninstall or --purge'

if [ "$(id -u)" -eq 0 ]; then
    fail 'refusing to run as root; install cagents from your user account'
fi

[ "$(uname -s)" = Linux ] || fail 'only Linux is supported'
case $(uname -m) in
    x86_64) ;;
    *) fail 'only x86_64 Linux is supported' ;;
esac
if ! GLIBC_VERSION=$(getconf GNU_LIBC_VERSION 2>/dev/null); then
    fail 'the x86_64 glibc release requires a glibc system'
fi
case $GLIBC_VERSION in
    glibc\ *) ;;
    *) fail 'the x86_64 glibc release requires a glibc system' ;;
esac
if [ "$UNINSTALL" -eq 0 ]; then
    # GNU_LIBC_VERSION has the form "glibc MAJOR.MINOR". Validate it before
    # creating directories, downloading files, or installing an update. Removal
    # keeps the existing platform policy so older installations can be uninstalled.
    if printf '%s\n' "$GLIBC_VERSION" | LC_ALL=C awk '
        NR != 1 || $0 !~ /^glibc [0-9]+\.[0-9]+$/ { invalid = 1 }
        { split($2, version, ".") }
        END {
            if (invalid || NR != 1) exit 2
            exit !(version[1] > 2 || (version[1] == 2 && version[2] >= 35))
        }
    '; then
        :
    else
        case $? in
            1) fail "glibc 2.35 or newer is required (found $GLIBC_VERSION)" ;;
            *) fail 'could not determine a valid glibc version' ;;
        esac
    fi
fi

: "${HOME:?HOME is not set}"
case $HOME in
    /*) ;;
    *) fail 'HOME must be an absolute path' ;;
esac

DATA_HOME=${XDG_DATA_HOME:-"$HOME/.local/share"}
case $DATA_HOME in
    /*) ;;
    *) fail 'XDG_DATA_HOME must be an absolute path' ;;
esac
CONFIG_HOME=${XDG_CONFIG_HOME:-"$HOME/.config"}
case $CONFIG_HOME in
    /*) ;;
    *) fail 'XDG_CONFIG_HOME must be an absolute path' ;;
esac

if [ -z "$PREFIX" ]; then
    PREFIX=$DATA_HOME/cagents-install
fi
case $PREFIX in
    /*) ;;
    *) fail '--prefix must be an absolute path' ;;
esac
while [ "$PREFIX" != / ] && [ "${PREFIX%/}" != "$PREFIX" ]; do
    PREFIX=${PREFIX%/}
done
case $PREFIX in
    *'
'*) fail '--prefix must not contain a newline' ;;
esac
[ "$PREFIX" != / ] || fail 'refusing to use / as the installation root'

# BEGIN shared uninstall
# install.sh and packaging/cagents-uninstall carry this block byte for byte, so
# both entry points remove an installation the same way; the installer
# coordinator contract compares the copies. The including script defines fail,
# read_daemon_status and stop_daemon_and_wait, and sets PROGRAM, PREFIX, HOME,
# DATA_HOME and CONFIG_HOME.

remove_owned_link() {
    link=$1
    if [ -L "$link" ]; then
        target=$(readlink "$link") || fail "cannot inspect $link"
        case $target in
            "$PREFIX/current"/*|"$PREFIX/entries"/*) rm -f "$link" ;;
        esac
    fi
}

# busctl's terse string array quotes spaces and uses C escapes. Translate its
# quoted strings to POSIX printf %b arguments, keeping each path on one line.
boot_manager_paths() (
    suffix=$1
    verb=$2
    shift 2
    query_manager() {
        busctl --user --no-pager --timeout=2s "$verb" org.freedesktop.systemd1 \
            /org/freedesktop/systemd1 org.freedesktop.systemd1.Manager "$@" 2>/dev/null 9>&-
    }
    # Match systemctl's preference for this runtime directory's manager over
    # a session bus address inherited from another login.
    if [ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] && [ -n "${XDG_RUNTIME_DIR:-}" ] \
        && [ -S "$XDG_RUNTIME_DIR/bus" ] \
        && reply=$(unset DBUS_SESSION_BUS_ADDRESS; query_manager "$@"); then
        :
    else
        reply=$(query_manager "$@") || return 1
    fi
    printf '%s\n' "$reply" | LC_ALL=C awk -v suffix="$suffix" -v property="$1" '
            /^as [0-9]+ / {
                sub(/^as [0-9]+ /, "")
                while (match($0, /^"([^"\\]|\\.)*"( |$)/)) {
                    path = substr($0, 2, RLENGTH - 1)
                    $0 = substr($0, RLENGTH + 1)
                    sub(/" ?$/, "", path)
                    if (property == "Environment") {
                        if (path ~ /^XDG_CONFIG_HOME=\//) name = "XDG_CONFIG_HOME"
                        else if (path ~ /^HOME=\//) name = "HOME"
                        else continue
                        path = substr(path, length(name) + 2)
                    }
                    encoded = ""
                    while (match(path, /\\([0-7][0-7][0-7]|.)/)) {
                        escape = substr(path, RSTART + 1, RLENGTH - 1)
                        encoded = encoded substr(path, 1, RSTART - 1)
                        if (length(escape) == 3)
                            encoded = encoded "\\0" escape
                        else if (escape == "\"" || escape == "\047")
                            encoded = encoded escape
                        else
                            encoded = encoded "\\" escape
                        path = substr(path, RSTART + RLENGTH)
                    }
                    if (property == "Environment") directory[name] = encoded path
                    else print encoded path suffix
                }
            }
            END {
                if (directory["XDG_CONFIG_HOME"] != "")
                    print directory["XDG_CONFIG_HOME"] "/systemd/user" suffix
                else if (directory["HOME"] != "")
                    print directory["HOME"] "/.config/systemd/user" suffix
            }'
)

# A name-only disable can remove unrelated links with the same name.
# This unit owns only its link from default.target.
remove_owned_boot_link() {
    [ -L "$1" ] && [ "$(readlink -f -- "$1" && printf .)" = "$local_fragment" ] || return 1
    rm -f -- "$1" || fail "cannot remove $1"
}

# The unit `cagents daemon boot enable` wrote, recognized by its first line;
# a unit of the same name someone else wrote stays.
remove_boot_unit() {
    unit=$CONFIG_HOME/systemd/user/dev.cagents.Cagents.Daemon.service
    [ -f "$unit" ] && [ ! -L "$unit" ] || return 0
    [ "$(sed -n '1{p;q;}' "$unit")" = '# Installed by `cagents daemon boot enable`; `cagents daemon boot disable` removes it.' ] \
        || return 0
    unit_name=${unit##*/}
    # Keep trailing newlines in paths during command substitution.
    local_fragment=$(readlink -f -- "$unit" && printf .) || return 0
    reload_user_manager=false
    if fragment=$(systemctl --user show --property=FragmentPath --value "$unit_name" 2>/dev/null && printf .); then
        newline='
'
        fragment=${fragment%"$newline."}
        case $fragment in
            /*)
                if [ "$(readlink -f -- "$fragment" && printf .)" = "$local_fragment" ]; then
                    reload_user_manager=true
                fi
                ;;
        esac
    fi
    # The managed fragment can be on an extra search path while systemd puts
    # the link in its own config root. Older systemd versions report system
    # links from GetUnitFileLinks, so also check the user manager's UnitPath.
    # If the manager omits its default search paths, its service environment
    # can still supply a candidate. Every candidate is checked against the unit.
    manager_paths_available=false
    if direct=$(boot_manager_paths '' call GetUnitFileLinks sb "$unit_name" false) && [ -n "$direct" ]; then
        manager_paths_available=true
    fi
    if searched=$(boot_manager_paths "/default.target.wants/$unit_name" get-property UnitPath); then
        manager_paths_available=true
    fi
    if from_environment=$(boot_manager_paths "/default.target.wants/$unit_name" get-property Environment) \
        && [ -n "$from_environment" ]; then
        manager_paths_available=true
    fi
    case $fragment in
        /*)
            if [ "$manager_paths_available" = false ]; then
                printf '%s: could not inspect the systemd user manager for boot links outside %s\n' \
                    "$PROGRAM" "$CONFIG_HOME/systemd/user" >&2
            fi
            ;;
    esac
    while IFS= read -r encoded; do
        wants=$(printf '%b' "$encoded")
        case $wants in
            /*/default.target.wants/"$unit_name")
                if remove_owned_boot_link "$wants"; then
                    reload_user_manager=true
                fi
                ;;
        esac
    done <<EOF
$direct
$searched
$from_environment
EOF
    remove_owned_boot_link "$CONFIG_HOME/systemd/user/default.target.wants/$unit_name" || :
    rm -f "$unit"
    if [ "$reload_user_manager" = true ]; then
        systemctl --user daemon-reload >/dev/null 2>&1 || :
    fi
}

is_managed_editor_launcher() {
    [ -f "$1" ] && [ ! -L "$1" ] \
        && [ "$(sed -n '2{p;q;}' "$1")" = '# cagents managed ceditor launcher v1' ]
}

remove_editor_launchers() {
    editor_link=$HOME/.local/bin/ceditor
    editor_launcher=$PREFIX/.ceditor-launcher
    # The installed updater publishes from its physical installation layout.
    editor_prefix=$(readlink -f -- "$PREFIX") || editor_prefix=$PREFIX
    if is_managed_editor_launcher "$editor_launcher" && [ -L "$editor_link" ]; then
        case $(readlink "$editor_link") in
            "$editor_launcher"|"$editor_prefix/.ceditor-launcher")
                legacy_bin=$HOME/.local/lib/ceditor/current/bin
                if [ -x "$legacy_bin/ceditor" ] \
                    && [ "$(cat "$legacy_bin/.ceditor-companions" 2>/dev/null)" = 'ceditor companions v1' ]; then
                    ln -sTf ../lib/ceditor/current/bin/ceditor "$editor_link"
                else
                    rm -f "$editor_link"
                fi
                ;;
        esac
    fi
    if is_managed_editor_launcher "$editor_launcher"; then rm -f "$editor_launcher"; fi
    for editor_asset in applications/io.github.cagents.ceditor.desktop \
        icons/hicolor/scalable/apps/io.github.cagents.ceditor.svg; do
        remove_owned_link "$DATA_HOME/$editor_asset"
        if [ -L "$DATA_HOME/$editor_asset" ]; then
            case $(readlink "$DATA_HOME/$editor_asset") in
                "$editor_prefix/current/share/$editor_asset"|"$editor_prefix/entries/${editor_asset##*/}")
                    rm -f "$DATA_HOME/$editor_asset"
                    ;;
            esac
        fi
    done
}

# Interpret one `cagents --json daemon status` reply. A daemon process that is
# present but not serving is starting or draining and can still own terminals,
# so it is neither running nor stopped.
classify_daemon_status() {
    case $1 in
        *'
'*) DAEMON_STATUS=unknown ;;
        '{"ok":true,"command":"daemon.status","data":{'*'"running":false'*'"daemon_present":true'*|\
        '{"ok":true,"command":"daemon.status","data":{'*'"daemon_present":true'*'"running":false'*|\
        '{"command":"daemon.status","data":{'*'"running":false,'*'"daemon_present":true'*'},"ok":true}'|\
        '{"command":"daemon.status","data":{'*'"daemon_present":true'*'"running":false,'*'},"ok":true}')
            DAEMON_STATUS=transitioning
            ;;
        '{"ok":true,"command":"daemon.status","data":{'*'"running":true'*|\
        '{"command":"daemon.status","data":{'*'"running":true,'*'},"ok":true}')
            DAEMON_STATUS=running
            ;;
        '{"ok":true,"command":"daemon.status","data":{'*'"running":false'*|\
        '{"command":"daemon.status","data":{'*'"running":false,'*'},"ok":true}')
            DAEMON_STATUS=stopped
            ;;
        *) DAEMON_STATUS=unknown ;;
    esac
}

# Validate every purge location before anything is removed.
resolve_purge_directories() {
    CACHE_HOME=${XDG_CACHE_HOME:-"$HOME/.cache"}
    case $CACHE_HOME in
        /*) ;;
        *) fail 'XDG_CACHE_HOME must be an absolute path' ;;
    esac
    STATE_HOME=${XDG_STATE_HOME:-"$HOME/.local/state"}
    case $STATE_HOME in
        /*) ;;
        *) fail 'XDG_STATE_HOME must be an absolute path' ;;
    esac
}

purge_user_data() {
    rm -rf "$CONFIG_HOME/cagents" "$DATA_HOME/cagents" "$CACHE_HOME/cagents" "$STATE_HOME/cagents"
}

# An in-app update keeps its job lock and logs in .update and holds the lock for
# the job's lifetime. Take it, creating it as the updater would if no update has
# run yet, and keep it until this process exits: an update cannot then start
# while the installation is removed. Brief status checks also take it, so wait
# a few seconds before calling it busy.
claim_updater_state() {
    update_state=$PREFIX/.update
    command -v flock >/dev/null 2>&1 \
        || fail 'flock is required to confirm that no application update is running; cagents was not removed'
    # The updater refuses state that others can read or write.
    uninstall_umask=$(umask)
    umask 077
    mkdir "$update_state" 2>/dev/null || :
    # Opening a FIFO or device here could block or act on something else.
    if [ -L "$update_state" ] || [ ! -d "$update_state" ] || [ -L "$update_state/lock" ] \
        || { [ -e "$update_state/lock" ] && [ ! -f "$update_state/lock" ]; }; then
        fail "unsafe updater state at $update_state; cagents was not removed"
    fi
    { command exec 9>>"$update_state/lock"; } 2>/dev/null \
        || fail "cannot open the updater lock at $update_state; cagents was not removed"
    umask "$uninstall_umask"
    # util-linux flock exits 1 only when the wait times out.
    if flock -w 5 9; then
        :
    elif [ "$?" -eq 1 ]; then
        fail 'an application update is in progress; let it finish, then retry; cagents was not removed'
    else
        fail "cannot lock the updater lock at $update_state; cagents was not removed"
    fi
}

# Runs a function while nothing else changes which versions are selected: the
# background service holds the same lock for the moment it does.
with_links_locked() (
    links_lock=$PREFIX/.stage.lock
    if [ -L "$links_lock" ] || { [ -e "$links_lock" ] && [ ! -f "$links_lock" ]; }; then
        fail "unsafe lock at $links_lock"
    fi
    umask 077
    { command exec 8>>"$links_lock"; } 2>/dev/null || fail "cannot open $links_lock"
    links_status=0
    flock -w 5 8 2>/dev/null || links_status=$?
    # An uninstall that ended meanwhile removed the file this one waited for.
    [ "$links_status" -ne 0 ] || [ "$links_lock" -ef /proc/self/fd/8 ] || links_status=1
    # util-linux flock exits 1 only when the wait times out. Go on without a
    # lock where the file system has none, as the AppImage does.
    [ "$links_status" -ne 1 ] \
        || fail "something else is changing the installation at $PREFIX; try again"
    "$@"
)

remove_versions() {
    rm -f "$PREFIX/current" || return 1
    # What the background service keeps beside the versions, and what a change
    # that was cut off left of it. A folder by one of these names isn't its.
    for file in "$PREFIX/previous" "$PREFIX/next" "$PREFIX/start" "$PREFIX/state.json" \
        "$PREFIX/.current.new" "$PREFIX/.previous.new" "$PREFIX/.next.new" \
        "$PREFIX/.start.new" "$PREFIX/.state.json.new" "$PREFIX"/.*.desktop.new; do
        rm -f "$file" 2>/dev/null || :
    done
    rm -rf "$PREFIX/versions" "$PREFIX/incoming" "$PREFIX/entries" \
        && rm -f "$PREFIX/.stage.lock"
}

# Succeeds for a marked installation root; reports and fails when there is none.
check_installation_marker() {
    if [ ! -e "$PREFIX/.cagents-install-root" ]; then
        printf '%s: no install.sh installation found at %s\n' "$PROGRAM" "$PREFIX" >&2
        return 1
    fi
    [ -f "$PREFIX/.cagents-install-root" ] && [ ! -L "$PREFIX/.cagents-install-root" ] \
        || fail "unsafe installation marker at $PREFIX"
    [ "$(cat "$PREFIX/.cagents-install-root")" = 'cagents install root' ] \
        || fail "unrecognized installation marker at $PREFIX"
}

uninstall_installation() {
    # Install refuses a symlinked root too. Through one, the leftover check and
    # the launcher link targets would not describe the real root.
    [ ! -L "$PREFIX" ] || fail "refusing to uninstall through symlink $PREFIX"
    check_installation_marker || return 0
    claim_updater_state
    # Another uninstall may have held the lock and removed this installation,
    # or its updater state, while this one waited.
    check_installation_marker || return 0
    [ "$update_state/lock" -ef "/proc/$$/fd/9" ] \
        || fail 'the installation changed while waiting for the updater lock; retry; cagents was not removed'
    if [ -L "$PREFIX/current" ]; then
        stop_daemon_and_wait "$PREFIX/current/bin/cagents"
    elif [ -e "$PREFIX/current" ]; then
        fail "refusing to remove non-symlink $PREFIX/current"
    fi

    remove_owned_link "$HOME/.local/bin/cagents"
    remove_owned_link "$DATA_HOME/applications/dev.cagents.Cagents.desktop"
    remove_owned_link "$DATA_HOME/icons/hicolor/scalable/apps/dev.cagents.Cagents.svg"
    remove_owned_link "$DATA_HOME/icons/hicolor/128x128/apps/dev.cagents.Cagents.png"
    remove_owned_link "$DATA_HOME/metainfo/dev.cagents.Cagents.metainfo.xml"
    remove_owned_link "$CONFIG_HOME/autostart/dev.cagents.Cagents.Daemon.desktop"
    remove_boot_unit
    remove_editor_launchers

    with_links_locked remove_versions || exit 1
    # Remove the held lock last: an updater that opens it meanwhile finds it
    # held rather than creating another.
    find "$update_state" -mindepth 1 -maxdepth 1 ! -name lock -exec rm -rf -- {} +
    # A later install refuses a non-empty root without this marker, so keep it
    # while anything else remains.
    uninstall_remaining=$(find "$PREFIX" -mindepth 1 -maxdepth 1 \
        ! -name .cagents-install-root ! -name .update -print)
    rm -f "$update_state/lock"
    if [ -z "$uninstall_remaining" ] && rmdir "$update_state" 2>/dev/null; then
        rm -f "$PREFIX/.cagents-install-root"
        rmdir "$PREFIX" 2>/dev/null || :
    else
        rmdir "$update_state" 2>/dev/null || :
        uninstall_remaining=$(find "$PREFIX" -mindepth 1 -maxdepth 1 ! -name .cagents-install-root -print)
        printf '%s: kept %s and its installation marker because it also contains:\n%s\n' \
            "$PROGRAM" "$PREFIX" "$uninstall_remaining" >&2
    fi
    if command -v gtk-update-icon-cache >/dev/null 2>&1; then
        gtk-update-icon-cache --force --ignore-theme-index "$DATA_HOME/icons/hicolor" >/dev/null 2>&1 || :
    fi
    if command -v update-desktop-database >/dev/null 2>&1; then
        update-desktop-database "$DATA_HOME/applications" >/dev/null 2>&1 || :
    fi
}
# END shared uninstall

# The version in a folder of versions/. An installer names the folder after
# it. The background service adds part of the hash of the version's own list
# of files, which says which version it is. The macOS installer, the AppImage,
# Cagents.app and the check of another computer carry this function too.
tree_version() {
    name=${1##*/} version=
    if [ -f "$1/.cagents-files.json" ] && [ ! -L "$1/.cagents-files.json" ]; then
        version=$(head -c 4096 "$1/.cagents-files.json" | LC_ALL=C tr ',{}' '\n\n\n' |
            LC_ALL=C sed -n 's/^[[:space:]]*"version"[[:space:]]*:[[:space:]]*"\([0-9][0-9A-Za-z.+~-]*\)"[[:space:]]*$/\1/p' |
            sed 1q)
    fi
    case $version in
        '' | *..*)
            version=${name%-base}
            case $version in
                *-[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f])
                    version=${version%-*}
                    ;;
                *) version=$name ;;
            esac
            ;;
    esac
    printf '%s\n' "$version"
}

# The folder below versions/ that has VERSION, or would have it.
version_folder() {
    if [ ! -e "$PREFIX/versions/$1" ] && [ ! -L "$PREFIX/versions/$1" ]; then
        # Of several builds of it, the one that ran here before.
        for folder in "$(readlink "$PREFIX/previous" 2>/dev/null || :)" "$PREFIX/versions/$1"-*; do
            folder=${folder##*/}
            [ -n "$folder" ] && [ -d "$PREFIX/versions/$folder" ] || continue
            [ "$(tree_version "$PREFIX/versions/$folder")" = "$1" ] || continue
            printf '%s\n' "$folder"
            return 0
        done
    fi
    printf '%s\n' "$1"
}

# Selects the version that LINK, prepared beside `current`, names. What waits
# and what there is to go back to were tried out with the version it leaves.
select_link() {
    if [ "$(readlink "$1")" = "$(readlink "$PREFIX/current" 2>/dev/null || :)" ]; then
        rm -f "$1"
        return
    fi
    if command -v sync >/dev/null 2>&1; then
        sync -f "$PREFIX/versions" 2>/dev/null || :
    fi
    rm -f "$PREFIX/next" "$PREFIX/previous" && mv -Tf "$1" "$PREFIX/current" || return 1
    if command -v sync >/dev/null 2>&1; then
        sync "$PREFIX" 2>/dev/null || :
    fi
}

# Selects the version from before again, with what belonged to it.
select_link_again() {
    mv -Tf "$1" "$PREFIX/current" || return 1
    for link in previous next; do
        case $link in previous) version=$PREVIOUS_LINK ;; next) version=$NEXT_LINK ;; esac
        [ -z "$version" ] || [ ! -d "$PREFIX/$version" ] || [ -L "$PREFIX/$link" ] \
            || ln -s "$version" "$PREFIX/$link" || :
    done
}

read_daemon_status() {
    daemon_cli=$1
    if daemon_output=$(installer_tool "$daemon_cli" --json daemon status 2>/dev/null 9>&-); then
        classify_daemon_status "$daemon_output"
    else
        DAEMON_STATUS=unknown
    fi
}

stop_daemon_and_wait() {
    daemon_cli=$1
    read_daemon_status "$daemon_cli"
    case $DAEMON_STATUS in
        stopped) return 0 ;;
        running) ;;
        transitioning) fail 'the background service is starting or stopping; retry once it has settled; installation was not changed' ;;
        *) fail 'cannot verify the background service'\''s status; installation was not changed' ;;
    esac

    DAEMON_SHUTDOWN_REQUESTED=1
    installer_tool "$daemon_cli" daemon stop --require-empty >/dev/null 9>&- \
        || fail 'the background service was not stopped: finish your chats and terminals, or end them with cagents daemon stop --confirm, then retry; installation was not changed'

    wait_for_daemon_shutdown "$daemon_cli"
}

wait_for_daemon_shutdown() {
    daemon_cli=$1
    daemon_wait=30
    while [ "$daemon_wait" -gt 0 ]; do
        read_daemon_status "$daemon_cli"
        [ "$DAEMON_STATUS" != stopped ] || return 0
        daemon_wait=$((daemon_wait - 1))
        [ "$daemon_wait" -eq 0 ] || sleep 1
    done
    fail 'could not verify that the background service stopped; installation was not changed'
}

prepare_daemon_upgrade() {
    daemon_cli=$1
    # Discover support without issuing an unknown mutation to a legacy CLI.
    if ! daemon_help=$(installer_tool "$daemon_cli" daemon --help 2>/dev/null) \
        || ! printf '%s\n' "$daemon_help" | awk '
            $1 == "prepare-upgrade" { supported = 1 }
            END { exit !supported }
        '; then
        fail 'the installed CLI cannot checkpoint upgrades; for the one-time legacy bootstrap, finish your chats and terminals, or end those you no longer need with the installed CLI, then retry once its background service has exited; installation was not changed'
    fi
    set -- --yes
    if [ -n "$RELAUNCH_AGENTS" ]; then
        relaunch_help=$(installer_tool "$daemon_cli" daemon prepare-upgrade --help 2>/dev/null) \
            || fail 'cannot inspect installed upgrade support; installation was not changed'
        if [ "$RELAUNCH_AGENTS" -eq 1 ]; then
            printf '%s\n' "$relaunch_help" | awk '$1 == "--relaunch-agents" { supported = 1 } END { exit !supported }' \
                || fail 'the installed CLI cannot record agent relaunch acceptance; finish the chats and terminals in the way before updating; installation was not changed'
            set -- "$@" --relaunch-agents
        # A CLI older than the setting never relaunches unless asked to.
        elif printf '%s\n' "$relaunch_help" | awk '$1 == "--no-relaunch-agents" { supported = 1 } END { exit !supported }'; then
            set -- "$@" --no-relaunch-agents
        fi
    fi
    DAEMON_SHUTDOWN_REQUESTED=1
    installer_tool "$daemon_cli" --json daemon prepare-upgrade "$@" >/dev/null \
        || fail 'saving the chats and terminals for the update failed; installation was not changed'
    wait_for_daemon_shutdown "$daemon_cli"
    DAEMON_STOPPED_FOR_SWITCH=1
    DAEMON_CHECKPOINTED=1
}

uninstall_cagents() {
    if [ "$PURGE" -eq 1 ]; then
        resolve_purge_directories
    fi
    uninstall_installation
    if [ "$PURGE" -eq 1 ]; then
        purge_user_data
        printf 'cagents program files and user data have been removed.\n'
    else
        printf 'cagents program files have been removed; user data was preserved.\n'
    fi
}

if [ "$UNINSTALL" -eq 1 ]; then
    uninstall_cagents
    exit 0
fi

case $VERSION in
    v*) VERSION=${VERSION#v} ;;
esac

LOCAL_ARCHIVE=${CAGENTS_ARCHIVE:-}
LOCAL_CHECKSUMS=${CAGENTS_CHECKSUMS:-}
if [ -n "$LOCAL_ARCHIVE" ]; then
    [ -f "$LOCAL_ARCHIVE" ] && [ -r "$LOCAL_ARCHIVE" ] || fail 'CAGENTS_ARCHIVE is not a readable regular file'
    if [ -z "$VERSION" ]; then
        archive_base=${LOCAL_ARCHIVE##*/}
        case $archive_base in
            cagents-*-x86_64-unknown-linux-gnu.tar.gz)
                VERSION=${archive_base#cagents-}
                VERSION=${VERSION%-x86_64-unknown-linux-gnu.tar.gz}
                ;;
            *) fail '--version is required when CAGENTS_ARCHIVE does not use the release filename' ;;
        esac
    fi
fi
if [ -n "$LOCAL_CHECKSUMS" ]; then
    [ -f "$LOCAL_CHECKSUMS" ] && [ -r "$LOCAL_CHECKSUMS" ] || fail 'CAGENTS_CHECKSUMS is not a readable regular file'
fi

REPOSITORY=${CAGENTS_REPOSITORY:-$DEFAULT_REPOSITORY}
validate_repository() {
    case $REPOSITORY in
        '<OWNER>/<REPO>'|'') fail 'set CAGENTS_REPOSITORY to the GitHub OWNER/REPO for this project' ;;
        *[!0-9A-Za-z_./-]*) fail 'CAGENTS_REPOSITORY contains unsafe characters' ;;
    esac
    owner=${REPOSITORY%%/*}
    repository_name=${REPOSITORY#*/}
    [ -n "$owner" ] && [ -n "$repository_name" ] && [ "$repository_name" = "${repository_name#*/}" ] \
        || fail 'CAGENTS_REPOSITORY must have the form OWNER/REPO'
}

need_command() {
    command -v "$1" >/dev/null 2>&1 || fail "required command not found: $1"
}

need_command awk
need_command mktemp
need_command sed
need_command tar
# Archive validation and extraction use the options selected by this installer.
unset TAR_OPTIONS
need_command readlink
[ -z "$PREPARE_CANDIDATE" ] || need_command sync

# A private repository's releases need a signed-in GitHub CLI; the canonical
# releases are public, so that advice would mislead there.
private_hint() {
    [ "$REPOSITORY" = CarsonBurke/cagents ] \
        || printf '; for a private repository, sign in with gh auth login --hostname github.com'
}

# curl only skips its default configuration when --disable is first.
CURL_OPTIONS="--disable --proto =https --tlsv1.2 --fail --location --silent --show-error"
AUTHENTICATED_GH=0
if [ -z "$VERSION" ] || [ -z "$LOCAL_ARCHIVE" ] || [ -z "$LOCAL_CHECKSUMS" ]; then
    validate_repository
    # The canonical releases are public: plain HTTPS downloads need no
    # account. Another repository may be private, so its releases go through
    # an authenticated GitHub CLI when there is one.
    if [ "$REPOSITORY" != CarsonBurke/cagents ] && command -v gh >/dev/null 2>&1 \
        && gh auth status --hostname github.com >/dev/null 2>&1; then
        AUTHENTICATED_GH=1
    fi
fi
if [ -z "$VERSION" ]; then
    if [ "$AUTHENTICATED_GH" -eq 1 ]; then
        latest_tag=$(gh release view --repo "github.com/$REPOSITORY" --json tagName --jq .tagName) \
            || fail 'could not resolve the latest release with the authenticated GitHub account'
        case $latest_tag in
            v*) VERSION=${latest_tag#v} ;;
            *) fail 'latest release must have a v* tag' ;;
        esac
    else
        need_command curl
        latest_url=$(curl $CURL_OPTIONS -o /dev/null -w '%{url_effective}' "https://github.com/$REPOSITORY/releases/latest") \
            || fail "could not resolve the latest release$(private_hint)"
        case $latest_url in
            https://github.com/"$REPOSITORY"/releases/tag/v*) VERSION=${latest_url##*/v} ;;
            *) fail 'latest release did not redirect to a v* tag' ;;
        esac
    fi
fi
case $VERSION in
    ''|[!0-9]*|*..*|*[!0-9A-Za-z.+~-]*) fail "unsafe release version: $VERSION" ;;
esac

ARCHIVE_NAME=cagents-$VERSION-x86_64-unknown-linux-gnu.tar.gz
TOP_LEVEL=cagents-$VERSION
TEMP_ROOT=${TMPDIR:-/tmp}
case $TEMP_ROOT in
    /*) ;;
    *) fail 'TMPDIR must be an absolute path' ;;
esac
DOWNLOAD_DIR=$(mktemp -d "$TEMP_ROOT/cagents-download.XXXXXX")
INSTALL_STAGE=
NEW_VERSION_DIR=
NEW_VERSION_PREPARED=0
NEW_VERSION_LOCAL_STAGE=0
NEW_VERSION_LOCAL_RECEIPT=
PRIVATE_LOCAL_STAGE=0
APPIMAGE_FIRST_INSTALL=0
NEW_VERSION_EXISTING=0
NEW_VERSION_FRESH=0
NEW_VERSION_RETAINED=0
EXISTING_INSTALLED=0
CANDIDATE_MARKER_MISMATCH=0
PENDING_RECOVERY_INSPECTED=0
PREPARED_MARKER_TEMP=
CURRENT_TEMP=
CURRENT_SWITCHED=0
PREVIOUS_LINK=
NEXT_LINK=
TRANSACTION_COMMITTED=0
HAD_CURRENT=0
PREVIOUS_CURRENT_TARGET=
ROLLBACK_OK=1
DAEMON_STOPPED_FOR_SWITCH=0
DAEMON_SHUTDOWN_REQUESTED=0
CENSUS_CAPTURED=0
RETAIN_RECOVERY=0
RECOVERY_OUTCOME_SETTLED=0
ORIGINAL_SERVICE_VERIFIED=0
INSTALL_CENSUS_PATH=${CAGENTS_INSTALL_CENSUS_PATH:-$DOWNLOAD_DIR/update-census.json}
INSTALL_OUTCOME_PATH=${CAGENTS_INSTALL_OUTCOME_PATH:-$DOWNLOAD_DIR/update-outcome.json}
DAEMON_CHECKPOINTED=0
OLD_DAEMON_WAS_RUNNING=0
KEEP_COMPATIBLE_DAEMON=0
DAEMON_STARTED=0
DAEMON_START_FAILED=0
PREUPDATE_NO_SOURCE=0
DAEMON_DEFERRED=0
DAEMON_START_ATTEMPTED=0
# The shared-model store's schema before the replacement daemon starts, which
# is the schema the previous daemon reads; `none` when there is no store yet.
STORE_SCHEMA_BEFORE=
# A store the replacement creates is converted back this far, the schema of
# releases before the converter.
OLDEST_STORE_SCHEMA=22
BIN_LINK=$HOME/.local/bin/cagents
DESKTOP_LINK=$DATA_HOME/applications/dev.cagents.Cagents.desktop
ICON_LINK=$DATA_HOME/icons/hicolor/scalable/apps/dev.cagents.Cagents.svg
RASTER_ICON_LINK=$DATA_HOME/icons/hicolor/128x128/apps/dev.cagents.Cagents.png
METAINFO_LINK=$DATA_HOME/metainfo/dev.cagents.Cagents.metainfo.xml
AUTOSTART_LINK=$CONFIG_HOME/autostart/dev.cagents.Cagents.Daemon.desktop
# Each link points at the same path, relative to a version root, through current.
BIN_MEMBER=bin/cagents
DESKTOP_MEMBER=share/applications/dev.cagents.Cagents.desktop
ICON_MEMBER=share/icons/hicolor/scalable/apps/dev.cagents.Cagents.svg
RASTER_ICON_MEMBER=share/icons/hicolor/128x128/apps/dev.cagents.Cagents.png
METAINFO_MEMBER=share/metainfo/dev.cagents.Cagents.metainfo.xml
AUTOSTART_MEMBER=share/autostart/dev.cagents.Cagents.Daemon.desktop
BIN_TARGET=$PREFIX/current/$BIN_MEMBER
DESKTOP_TARGET=$PREFIX/current/$DESKTOP_MEMBER
ICON_TARGET=$PREFIX/current/$ICON_MEMBER
RASTER_ICON_TARGET=$PREFIX/current/$RASTER_ICON_MEMBER
METAINFO_TARGET=$PREFIX/current/$METAINFO_MEMBER
AUTOSTART_TARGET=$PREFIX/current/$AUTOSTART_MEMBER
EDITOR_BIN_LINK=$HOME/.local/bin/ceditor
EDITOR_LAUNCHER=$PREFIX/.ceditor-launcher
EDITOR_LAUNCHER_VERSION=2
EDITOR_DESKTOP_MEMBER=share/applications/io.github.cagents.ceditor.desktop
EDITOR_ICON_MEMBER=share/icons/hicolor/scalable/apps/io.github.cagents.ceditor.svg
EDITOR_DESKTOP_LINK=$DATA_HOME/${EDITOR_DESKTOP_MEMBER#share/}
EDITOR_ICON_LINK=$DATA_HOME/${EDITOR_ICON_MEMBER#share/}
LEGACY_EDITOR_LINK=../lib/ceditor/current/bin/ceditor
EDITOR_LAUNCHER_TEMP=
EDITOR_BIN_LINK_TEMP=
EDITOR_LAUNCHER_CREATED=0
EDITOR_BIN_LINK_CREATED=0
EDITOR_BIN_LINK_MIGRATED=0
EDITOR_DESKTOP_LINK_CREATED=0
EDITOR_ICON_LINK_CREATED=0
BIN_LINK_CREATED=0
DESKTOP_LINK_CREATED=0
ICON_LINK_CREATED=0
RASTER_ICON_LINK_CREATED=0
METAINFO_LINK_CREATED=0
AUTOSTART_LINK_CREATED=0
# Set just before an identical copy at a link path moves aside to its backup.
BIN_LINK_ADOPTED=0
DESKTOP_LINK_ADOPTED=0
ICON_LINK_ADOPTED=0
RASTER_ICON_LINK_ADOPTED=0
METAINFO_LINK_ADOPTED=0
AUTOSTART_LINK_ADOPTED=0
PREVIOUS_VERSION_DIR=

# An identical copy found at a link path is moved here, beside it, until the
# transaction commits, so a rollback can put the original file back.
link_backup_path() {
    printf '%s/.%s.cagents-install.%s\n' "${1%/*}" "${1##*/}" "$$"
}

# Restores or discards one adopted copy. The original returns only over this
# installer's own link or an empty path; anything else there is left alone.
settle_adopted_link() {
    settle_adopted=$1
    settle_link=$2
    settle_target=$3
    [ "$settle_adopted" -eq 1 ] || return 0
    settle_backup=$(link_backup_path "$settle_link")
    [ -e "$settle_backup" ] || [ -L "$settle_backup" ] || return 0
    if [ "$TRANSACTION_COMMITTED" -eq 1 ]; then
        rm -f "$settle_backup" || :
    elif { [ -L "$settle_link" ] && [ "$(readlink "$settle_link" 2>/dev/null || :)" = "$settle_target" ]; } \
        || { [ ! -e "$settle_link" ] && [ ! -L "$settle_link" ]; }; then
        if mv -fT "$settle_backup" "$settle_link"; then
            printf '%s: installation rolled back; restored the original file at %s\n' \
                "$PROGRAM" "$settle_link" >&2
        else
            printf '%s: could not restore %s; the original file is at %s\n' \
                "$PROGRAM" "$settle_link" "$settle_backup" >&2
        fi
    else
        printf '%s: %s changed during installation; the original file is at %s\n' \
            "$PROGRAM" "$settle_link" "$settle_backup" >&2
    fi
}
remove_created_link() {
    if [ "$1" -eq 1 ] && [ -L "$2" ] \
        && [ "$(readlink "$2" 2>/dev/null || :)" = "$3" ]; then
        rm -f "$2" || :
    fi
}

replace_editor_bin_link() {
    editor_link_temp=$(link_backup_path "$EDITOR_BIN_LINK")
    [ ! -e "$editor_link_temp" ] && [ ! -L "$editor_link_temp" ] || return 1
    EDITOR_BIN_LINK_TEMP=$editor_link_temp
    ln -sT "$2" "$EDITOR_BIN_LINK_TEMP" \
        && [ -L "$EDITOR_BIN_LINK" ] && [ "$(readlink "$EDITOR_BIN_LINK")" = "$1" ] \
        && mv -Tf "$EDITOR_BIN_LINK_TEMP" "$EDITOR_BIN_LINK"
}

remove_editor_link_temp() {
    if [ -n "$EDITOR_BIN_LINK_TEMP" ]; then
        rm -f "$EDITOR_BIN_LINK_TEMP" || :
        EDITOR_BIN_LINK_TEMP=
    fi
}

settle_editor_launchers() {
    remove_editor_link_temp
    if [ "$TRANSACTION_COMMITTED" -eq 0 ] && [ "$ROLLBACK_OK" -eq 1 ]; then
        remove_created_link "$EDITOR_BIN_LINK_CREATED" "$EDITOR_BIN_LINK" "$EDITOR_LAUNCHER"
        remove_created_link "$EDITOR_DESKTOP_LINK_CREATED" "$EDITOR_DESKTOP_LINK" "$PREFIX/current/$EDITOR_DESKTOP_MEMBER"
        remove_created_link "$EDITOR_ICON_LINK_CREATED" "$EDITOR_ICON_LINK" "$PREFIX/current/$EDITOR_ICON_MEMBER"
        if [ "$EDITOR_BIN_LINK_MIGRATED" -eq 1 ] && [ -L "$EDITOR_BIN_LINK" ] \
            && [ "$(readlink "$EDITOR_BIN_LINK" 2>/dev/null || :)" = "$EDITOR_LAUNCHER" ]; then
            replace_editor_bin_link "$EDITOR_LAUNCHER" "$LEGACY_EDITOR_LINK" \
                || printf '%s: could not restore the source editor link at %s\n' "$PROGRAM" "$EDITOR_BIN_LINK" >&2
            remove_editor_link_temp
        fi
        if [ "$EDITOR_LAUNCHER_CREATED" -eq 1 ] \
            && { [ ! -L "$EDITOR_BIN_LINK" ] || [ "$(readlink "$EDITOR_BIN_LINK" 2>/dev/null || :)" != "$EDITOR_LAUNCHER" ]; } \
            && [ ! -L "$EDITOR_LAUNCHER" ] && [ "$EDITOR_LAUNCHER" -ef "$EDITOR_LAUNCHER_TEMP" ]; then
            rm -f "$EDITOR_LAUNCHER" || :
        fi
    fi
    [ -n "$EDITOR_LAUNCHER_TEMP" ] || return 0

    editor_launcher_backup=$EDITOR_LAUNCHER_TEMP.previous
    if [ -f "$editor_launcher_backup" ]; then
        if [ "$TRANSACTION_COMMITTED" -eq 1 ] || [ "$ROLLBACK_OK" -eq 0 ] \
            || [ "$EDITOR_LAUNCHER" -ef "$editor_launcher_backup" ]; then
            rm -f "$editor_launcher_backup" || :
        elif ! { [ ! -L "$EDITOR_LAUNCHER" ] && [ "$EDITOR_LAUNCHER" -ef "$EDITOR_LAUNCHER_TEMP" ] \
            && mv -fT "$editor_launcher_backup" "$EDITOR_LAUNCHER"; }; then
            printf '%s: could not restore %s; the original file is at %s\n' \
                "$PROGRAM" "$EDITOR_LAUNCHER" "$editor_launcher_backup" >&2
        fi
    fi
    rm -f "$EDITOR_LAUNCHER_TEMP" "$EDITOR_LAUNCHER_TEMP.next" || :
}

# These commands belong to the verified candidate, including after current
# rolls back to a release that cannot report recovery inventory itself.
verify_update_census() {
    set -- daemon verify-update-census --census "$INSTALL_CENSUS_PATH" \
        --outcome "$INSTALL_OUTCOME_PATH" "$@"
    [ "$STAGE_ONLY" -eq 0 ] || set -- "$@" --allow-absent
    installer_tool "$CANDIDATE_COORDINATOR" "$@" >/dev/null
}
verify_original_census() {
    # A different ready daemon can be valid recovery without being the source.
    # Only the unchanged, authenticated source permits rewinding its binaries.
    installer_tool "$CANDIDATE_COORDINATOR" daemon verify-update-census \
        --census "$INSTALL_CENSUS_PATH" --outcome "$INSTALL_OUTCOME_PATH" \
        --require-original >/dev/null 2>&1
}
verify_absent_census() {
    installer_tool "$CANDIDATE_COORDINATOR" daemon verify-update-census \
        --census "$INSTALL_CENSUS_PATH" --outcome "$INSTALL_OUTCOME_PATH" \
        --require-absent >/dev/null 2>&1
}
inspect_update_recovery() {
    installer_tool "$CANDIDATE_COORDINATOR" daemon inspect-update-recovery \
        --census "$INSTALL_CENSUS_PATH" --outcome "$INSTALL_OUTCOME_PATH" \
        --candidate-cli "$NEW_VERSION_DIR/bin/cagents" >/dev/null
}
mark_retained_candidate() {
    if [ "$NEW_VERSION_FRESH" -eq 1 ] && [ "$NEW_VERSION_PREPARED" -eq 0 ] \
        && [ -z "$NEW_VERSION_LOCAL_RECEIPT" ] \
        && [ "$NEW_VERSION_RETAINED" -eq 0 ]; then
        # This private marker permits only a later archive/tree revalidation.
        # It grants neither recovery custody nor authority over a daemon.
        retained_temp=$NEW_VERSION_DIR/.retained-marker.$$
        if (umask 077; set -C; retained_marker_contents > "$retained_temp") \
            && mv -Tf "$retained_temp" "$NEW_VERSION_DIR/$RETAINED_MARKER"; then
            NEW_VERSION_RETAINED=1
        else
            rm -f "$retained_temp" || :
            printf '%s: could not record retained-candidate retry metadata; keep the candidate for inspection\n' "$PROGRAM" >&2
        fi
    fi
}
retain_recovery_evidence() {
    RETAIN_RECOVERY=1
    mark_retained_candidate
    recovery_executable=$(printf '%s' "$NEW_VERSION_DIR/bin/cagents" | sed "s/'/'\\\\''/g")
    printf "%s: could not verify that the background service is ready; retained the candidate and recovery evidence at %s and %s. Inspect with '%s' --no-start daemon status and '%s' --no-start terminal list.\n" \
        "$PROGRAM" "$NEW_VERSION_DIR" "$INSTALL_OUTCOME_PATH" "$recovery_executable" "$recovery_executable" >&2
}
print_candidate_start_command() {
    recovery_executable=$(printf '%s' "$NEW_VERSION_DIR/bin/cagents" | sed "s/'/'\\\\''/g")
    printf "%s: could not verify that the selected background service is ready. Start it with '%s' daemon start, then inspect '%s' --no-start daemon status and '%s' --no-start terminal list.\n" \
        "$PROGRAM" "$recovery_executable" "$recovery_executable" "$recovery_executable" >&2
}
inspect_pending_update_recovery() {
    set -- daemon inspect-pending-update-recovery --candidate-cli "$NEW_VERSION_DIR/bin/cagents"
    if [ "$CENSUS_CAPTURED" -eq 1 ] || [ -n "${CAGENTS_INSTALL_CENSUS_PATH:-}" ]; then
        set -- "$@" --census "$INSTALL_CENSUS_PATH"
    fi
    installer_tool "$CANDIDATE_COORDINATOR" "$@" >/dev/null
}
cleanup() {
    cleanup_status=$?
    if [ -n "$INSTALL_STAGE" ]; then
        rm -rf "$INSTALL_STAGE" || :
    fi
    if [ -n "$CURRENT_TEMP" ]; then
        rm -f "$CURRENT_TEMP" || :
    fi
    if [ -n "$PREPARED_MARKER_TEMP" ]; then
        rm -f "$PREPARED_MARKER_TEMP" || :
    fi

    if [ "$TRANSACTION_COMMITTED" -eq 0 ] && [ -n "$NEW_VERSION_DIR" ] \
        && [ "$CENSUS_CAPTURED" -eq 1 ]; then
        read_daemon_status "$NEW_VERSION_DIR/bin/cagents"
        if [ "$DAEMON_STATUS" != stopped ]; then
            if verify_original_census; then
                ORIGINAL_SERVICE_VERIFIED=1
            else
                # A recovery writer can start before this shell's start call,
                # including during launcher publication. Keep its installation.
                TRANSACTION_COMMITTED=1
                RETAIN_RECOVERY=1
                mark_retained_candidate
                if ! verify_update_census; then
                    # Unknown status can conceal Prepared recovery. Preserve
                    # its exact shared-owner command instead of only status.
                    inspect_update_recovery || :
                    retain_recovery_evidence
                fi
                RECOVERY_OUTCOME_SETTLED=1
                printf '%s: the original background service could not be verified; retained the candidate and recovery evidence instead of rewinding its binaries\n' \
                    "$PROGRAM" >&2
            fi
        fi
    fi
    if [ "$TRANSACTION_COMMITTED" -eq 0 ] && [ "$CURRENT_SWITCHED" -eq 1 ] \
        && [ "$ORIGINAL_SERVICE_VERIFIED" -eq 0 ] \
        && { [ "$RESTART_DAEMON" -eq 1 ] || [ "$DAEMON_SHUTDOWN_REQUESTED" -eq 1 ]; }; then
        # Keep a capable target selected while a Prepared checkpoint blocks
        # rollback. Repointing current first could strand an older source.
        if ! inspect_update_recovery; then
            TRANSACTION_COMMITTED=1
            retain_recovery_evidence
            RECOVERY_OUTCOME_SETTLED=1
            cleanup_status=1
        fi
    fi

    # Any daemon of the new version that started after current switched, the
    # installer's or one a launcher started, may have converted the
    # shared-model store past what the restored daemon reads. The replacement
    # converts it back to the schema recorded before the switch; that does
    # nothing if the store was not converted, and refuses while a daemon runs.
    # The previous release is never run to ask, since releases before the
    # converter take no options and would start a daemon instead. Without the
    # conversion the restored daemon could not open the store, so the new
    # installation is retained instead.
    if [ "$TRANSACTION_COMMITTED" -eq 0 ] && [ "$CURRENT_SWITCHED" -eq 1 ] \
        && [ -n "$STORE_SCHEMA_BEFORE" ]; then
        restored_schema=$STORE_SCHEMA_BEFORE
        [ "$restored_schema" != none ] || restored_schema=$OLDEST_STORE_SCHEMA
        if ! installer_lease_tool "$NEW_VERSION_DIR/bin/cagents" daemon downgrade-store "$restored_schema" >/dev/null; then
            TRANSACTION_COMMITTED=1
            RETAIN_RECOVERY=1
            mark_retained_candidate
            printf '%s: could not convert the shared-model store back to schema %s, which the previous version reads; retained the new installation, which reads the store\n' \
                "$PROGRAM" "$restored_schema" >&2
            if inspect_update_recovery; then
                if [ -n "${CAGENTS_DAEMON_LEASE_FD:-}" ]; then
                    retain_recovery_evidence
                    print_candidate_start_command
                else
                    candidate_start_completed=0
                    if installer_start_candidate "$NEW_VERSION_DIR/bin/cagents" >/dev/null; then
                        candidate_start_completed=1
                    fi
                    if ! verify_update_census; then
                        # Either exit status can leave a serving or starting
                        # process. Preserve it and the failed census receipt.
                        read_daemon_status "$NEW_VERSION_DIR/bin/cagents"
                        candidate_after_start=$DAEMON_STATUS
                        pending_after_start=1
                        if inspect_pending_update_recovery; then pending_after_start=0; fi
                        retain_recovery_evidence
                        if [ "$candidate_start_completed" -eq 1 ]; then
                            printf '%s: the command that starts the background service completed, but readiness and the original inventory remain unverified; keep any running background service running and use the inspection commands above\n' \
                                "$PROGRAM" >&2
                        elif [ "$candidate_after_start" = stopped ] && [ "$pending_after_start" -eq 0 ] \
                            && inspect_update_recovery; then
                            print_candidate_start_command
                        else
                            printf '%s: the command that starts the background service failed, but a stopped service was not proven; keep any running background service running and use the inspection commands above\n' \
                                "$PROGRAM" >&2
                        fi
                    fi
                fi
                RECOVERY_OUTCOME_SETTLED=1
            else
                retain_recovery_evidence
                RECOVERY_OUTCOME_SETTLED=1
            fi
        fi
    fi

    if [ "$TRANSACTION_COMMITTED" -eq 0 ] && [ "$CURRENT_SWITCHED" -eq 1 ]; then
        if [ ! -L "$PREFIX/current" ] || [ "$(readlink "$PREFIX/current" 2>/dev/null || :)" != "versions/$VERSION" ]; then
            ROLLBACK_OK=0
            printf '%s: current changed independently; retained both version trees for recovery at %s\n' "$PROGRAM" "$PREFIX" >&2
        elif [ "$HAD_CURRENT" -eq 1 ]; then
            rollback_current=$PREFIX/.rollback.$$
            rm -f "$rollback_current" || ROLLBACK_OK=0
            if [ "$ROLLBACK_OK" -eq 1 ] \
                && ln -s "$PREVIOUS_CURRENT_TARGET" "$rollback_current" \
                && { with_links_locked select_link_again "$rollback_current" 2>/dev/null \
                    || select_link_again "$rollback_current"; }; then
                :
            else
                ROLLBACK_OK=0
                rm -f "$rollback_current" || :
                printf '%s: failed to restore the previous current version at %s\n' \
                    "$PROGRAM" "$PREFIX" >&2
            fi
        else
            rm -f "$PREFIX/current" || ROLLBACK_OK=0
        fi
    fi
    if [ "$TRANSACTION_COMMITTED" -eq 0 ] \
        && [ "$DAEMON_SHUTDOWN_REQUESTED" -eq 1 ] \
        && [ "$OLD_DAEMON_WAS_RUNNING" -eq 1 ] \
        && [ -z "${CAGENTS_DAEMON_LEASE_FD:-}" ] \
        && [ "$ROLLBACK_OK" -eq 1 ]; then
        # Prepared checkpoints can require the target's recovery implementation.
        # A successful old startup is never proof that its terminals returned.
        read_daemon_status "$PREFIX/current/bin/cagents"
        if [ "$DAEMON_STATUS" = running ]; then
            if ! verify_update_census; then
                retain_recovery_evidence
                cleanup_status=1
            fi
        elif inspect_update_recovery; then
            if installer_tool "$PREFIX/current/bin/cagents" daemon start >/dev/null \
                && verify_update_census; then
                :
            else
                retain_recovery_evidence
                cleanup_status=1
            fi
        else
            retain_recovery_evidence
            cleanup_status=1
        fi
    elif [ "$cleanup_status" -ne 0 ] && [ "$CENSUS_CAPTURED" -eq 1 ] \
        && [ "$RECOVERY_OUTCOME_SETTLED" -eq 0 ]; then
        # The worker owns restart while it retains the handoff reservation.
        # Report typed evidence about current if serving, otherwise the
        # checkpoint's required next owner; never borrow a lock as readiness.
        read_daemon_status "$PREFIX/current/bin/cagents"
        if [ "$DAEMON_STATUS" = running ]; then
            if ! verify_update_census; then retain_recovery_evidence; fi
        else
            inspect_update_recovery || :
            # No Prepared blocker only permits a future start. It does not
            # establish readiness or prove that any terminals are restored.
            retain_recovery_evidence
        fi
    fi

    if [ "$TRANSACTION_COMMITTED" -eq 0 ] \
        && [ "$ROLLBACK_OK" -eq 1 ] \
        && [ "$BIN_LINK_CREATED" -eq 1 ] && [ -L "$BIN_LINK" ] \
        && [ "$(readlink "$BIN_LINK" 2>/dev/null || :)" = "$BIN_TARGET" ]; then
        rm -f "$BIN_LINK" || :
    fi
    if [ "$TRANSACTION_COMMITTED" -eq 0 ] \
        && [ "$ROLLBACK_OK" -eq 1 ] \
        && [ "$DESKTOP_LINK_CREATED" -eq 1 ] && [ -L "$DESKTOP_LINK" ] \
        && [ "$(readlink "$DESKTOP_LINK" 2>/dev/null || :)" = "$DESKTOP_TARGET" ]; then
        rm -f "$DESKTOP_LINK" || :
    fi
    if [ "$TRANSACTION_COMMITTED" -eq 0 ] \
        && [ "$ROLLBACK_OK" -eq 1 ] \
        && [ "$ICON_LINK_CREATED" -eq 1 ] && [ -L "$ICON_LINK" ] \
        && [ "$(readlink "$ICON_LINK" 2>/dev/null || :)" = "$ICON_TARGET" ]; then
        rm -f "$ICON_LINK" || :
    fi
    if [ "$TRANSACTION_COMMITTED" -eq 0 ] \
        && [ "$ROLLBACK_OK" -eq 1 ] \
        && [ "$RASTER_ICON_LINK_CREATED" -eq 1 ] && [ -L "$RASTER_ICON_LINK" ] \
        && [ "$(readlink "$RASTER_ICON_LINK" 2>/dev/null || :)" = "$RASTER_ICON_TARGET" ]; then
        rm -f "$RASTER_ICON_LINK" || :
    fi
    if [ "$TRANSACTION_COMMITTED" -eq 0 ] \
        && [ "$ROLLBACK_OK" -eq 1 ] \
        && [ "$METAINFO_LINK_CREATED" -eq 1 ] && [ -L "$METAINFO_LINK" ] \
        && [ "$(readlink "$METAINFO_LINK" 2>/dev/null || :)" = "$METAINFO_TARGET" ]; then
        rm -f "$METAINFO_LINK" || :
    fi
    if [ "$TRANSACTION_COMMITTED" -eq 0 ] \
        && [ "$ROLLBACK_OK" -eq 1 ] \
        && [ "$AUTOSTART_LINK_CREATED" -eq 1 ] && [ -L "$AUTOSTART_LINK" ] \
        && [ "$(readlink "$AUTOSTART_LINK" 2>/dev/null || :)" = "$AUTOSTART_TARGET" ]; then
        rm -f "$AUTOSTART_LINK" || :
    fi
    settle_adopted_link "$BIN_LINK_ADOPTED" "$BIN_LINK" "$BIN_TARGET"
    settle_adopted_link "$DESKTOP_LINK_ADOPTED" "$DESKTOP_LINK" "$DESKTOP_TARGET"
    settle_adopted_link "$ICON_LINK_ADOPTED" "$ICON_LINK" "$ICON_TARGET"
    settle_adopted_link "$RASTER_ICON_LINK_ADOPTED" "$RASTER_ICON_LINK" "$RASTER_ICON_TARGET"
    settle_adopted_link "$METAINFO_LINK_ADOPTED" "$METAINFO_LINK" "$METAINFO_TARGET"
    settle_adopted_link "$AUTOSTART_LINK_ADOPTED" "$AUTOSTART_LINK" "$AUTOSTART_TARGET"
    settle_editor_launchers

    if [ "$TRANSACTION_COMMITTED" -eq 0 ] \
        && [ -n "$NEW_VERSION_DIR" ] && [ "$ROLLBACK_OK" -eq 1 ] \
        && [ "$NEW_VERSION_PREPARED" -eq 0 ] \
        && [ "$NEW_VERSION_EXISTING" -eq 0 ] \
        && [ "$RETAIN_RECOVERY" -eq 0 ]; then
        rm -rf "$NEW_VERSION_DIR" || :
    fi
    if [ "$RETAIN_RECOVERY" -eq 0 ]; then
        rm -rf "$DOWNLOAD_DIR" || :
    else
        # Preserve the small census/receipt evidence. The installed candidate
        # remains available for inspection; do not strand large archive and
        # extracted executable copies in a possibly RAM-backed TMPDIR.
        rm -f "$ARCHIVE_PATH" "$CHECKSUMS_PATH" \
            "$CANDIDATE_COORDINATOR" "$CANDIDATE_INSPECTOR" || :
    fi
    exit "$cleanup_status"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
umask 077

# An update holds the launch fence while this script puts the new version
# beside the running one, and cagents takes no message and starts no agent as
# long as it is held. Checking and unpacking the archive changes nothing that is
# in use, so the fence is free until the new version is put in place. The
# descriptor is the update's own open file: this lets go and takes hold for the
# update too. What an earlier one left of this version is only touched with the
# fence held.
LAUNCH_FENCE_FREE=0
NEW_VERSION_ON_DISK=0
free_launch_fence() {
    [ -n "$PREPARE_CANDIDATE" ] || { [ "$STAGE_FOR_UPGRADE" -eq 1 ] && [ -L "$PREFIX/current" ]; } || return 0
    [ -n "${CAGENTS_UI_UPDATE_GUARD_FD:-}" ] && [ ! -e "$PREFIX/versions/$VERSION" ] \
        && [ ! -L "$PREFIX/versions/$VERSION" ] || return 0
    # Without a flock that can take it back in time, it stays held.
    if flock -x -w 1 "$CAGENTS_UI_UPDATE_GUARD_FD" 2>/dev/null \
        && flock -u "$CAGENTS_UI_UPDATE_GUARD_FD" 2>/dev/null; then
        LAUNCH_FENCE_FREE=1
    fi
}
hold_launch_fence() {
    if [ "$LAUNCH_FENCE_FREE" -eq 1 ]; then
        flock -x -w 60 "$CAGENTS_UI_UPDATE_GUARD_FD" \
            || fail 'cagents is starting or being installed elsewhere; try again in a moment'
        LAUNCH_FENCE_FREE=0
    fi
    set -- verify-install-guard
    if [ "$STAGE_ONLY" -eq 1 ] || [ -n "$PREPARE_CANDIDATE" ]; then
        set -- "$@" --stage-only
    fi
    installer_tool "$COORDINATOR" "$@" >/dev/null \
        || fail 'inherited application update fence is invalid; installation was not changed'
}
free_launch_fence

ARCHIVE_PATH=$DOWNLOAD_DIR/$ARCHIVE_NAME
CHECKSUMS_PATH=$DOWNLOAD_DIR/SHA256SUMS

download_release_asset() {
    asset_name=$1
    asset_path=$2
    if [ "$AUTHENTICATED_GH" -eq 1 ]; then
        gh release download "v$VERSION" --repo "github.com/$REPOSITORY" \
            --pattern "$asset_name" --output "$asset_path" \
            || fail "could not download $asset_name with the authenticated GitHub account"
    else
        need_command curl
        curl $CURL_OPTIONS -o "$asset_path" \
            "https://github.com/$REPOSITORY/releases/download/v$VERSION/$asset_name" \
            || fail "could not download $asset_name$(private_hint)"
    fi
}

if [ -n "$LOCAL_ARCHIVE" ]; then
    cp "$LOCAL_ARCHIVE" "$ARCHIVE_PATH"
else
    download_release_asset "$ARCHIVE_NAME" "$ARCHIVE_PATH"
fi
if [ -n "$LOCAL_CHECKSUMS" ]; then
    cp "$LOCAL_CHECKSUMS" "$CHECKSUMS_PATH"
else
    download_release_asset SHA256SUMS "$CHECKSUMS_PATH"
fi

if ! EXPECTED_HASH=$(awk -v target="$ARCHIVE_NAME" '
    NF == 0 { next }
    NF != 2 || length($1) != 64 || $1 !~ /^[0123456789abcdefABCDEF]+$/ { bad = 1; next }
    $2 == target { matches++; hash = tolower($1) }
    END {
        if (bad || matches != 1) exit 1
        print hash
    }
' "$CHECKSUMS_PATH"); then
    fail 'SHA256SUMS is malformed or does not contain exactly one archive checksum'
fi

command -v sha256sum >/dev/null 2>&1 || command -v shasum >/dev/null 2>&1 \
    || fail 'sha256sum or shasum is required'
file_sha256() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{ print tolower($1) }'
    else
        shasum -a 256 "$1" | awk '{ print tolower($1) }'
    fi
}
stdin_sha256() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum | awk '{ print tolower($1) }'
    else
        shasum -a 256 | awk '{ print tolower($1) }'
    fi
}
ACTUAL_HASH=$(file_sha256 "$ARCHIVE_PATH")
[ "$ACTUAL_HASH" = "$EXPECTED_HASH" ] || fail 'archive SHA-256 verification failed'

LOCAL_STAGE_ARCHIVE_MARKER=.cagents-local-stage-archive-v1
LOCAL_FIRST_INSTALL_MARKER=.cagents-local-first-install-v1
check_local_stage_directories() {
    local_stage_uid=$(id -u)
    for directory do
        [ "$(find "$directory" -maxdepth 0 -type d -uid "$local_stage_uid" ! -perm /022 -print)" = "$directory" ] \
            || fail 'unsafe local stage archive receipt'
    done
}
check_local_stage_archive() {
    NEW_VERSION_LOCAL_RECEIPT=
    for receipt_name in "$LOCAL_STAGE_ARCHIVE_MARKER" "$LOCAL_FIRST_INSTALL_MARKER"; do
        receipt=$PREFIX/versions/$VERSION/$receipt_name
        [ -e "$receipt" ] || [ -L "$receipt" ] || continue
        [ "$STAGE_FOR_UPGRADE" -eq 1 ] && [ "$NEW_VERSION_PREPARED" -eq 0 ] \
            || fail 'the private stage requires the local installer and its verified archive'
        check_local_stage_directories "$PREFIX" "$PREFIX/versions" "$PREFIX/versions/$VERSION"
        [ -z "$NEW_VERSION_LOCAL_RECEIPT" ] \
            && [ "$(find "$receipt" -maxdepth 0 -type f -uid "$local_stage_uid" -perm 0600 -print)" = "$receipt" ] \
            || fail 'unsafe local stage archive receipt'
        [ "$(cat "$receipt")" = "$ACTUAL_HASH" ] \
            || fail 'the staged archive differs from the original private stage'
        NEW_VERSION_LOCAL_RECEIPT=$receipt_name
    done
}

if [ "$STAGE_FOR_UPGRADE" -eq 1 ]; then
    # The wrapper pins the saved input across the copy. Check the installer's
    # own receipt as well, before extracting or executing any coordinator.
    [ "${CAGENTS_LOCAL_STAGE_SHA256:-$ACTUAL_HASH}" = "$ACTUAL_HASH" ] \
        || fail 'the staged archive differs from the original private stage'
    check_local_stage_archive
fi

ARCHIVE_LIST=$DOWNLOAD_DIR/archive.list
ARCHIVE_VERBOSE=$DOWNLOAD_DIR/archive.verbose
write_archive_inventory() {
    case $(LC_ALL=C tar --version 2>/dev/null || :) in
        'tar (GNU tar) '*)
            # Numeric owners leave the first double quote to the member name.
            # C quoting preserves whitespace and escapes embedded record separators.
            LC_ALL=C tar -tvzf "$1" --numeric-owner --quoting-style=c > "$3" \
                || fail 'archive metadata cannot be listed'
            quoted_names=1
            names_output=$2
            ;;
        *)
            LC_ALL=C tar -tzf "$1" > "$2" || fail 'archive cannot be listed'
            LC_ALL=C tar -tvzf "$1" > "$3" || fail 'archive metadata cannot be listed'
            quoted_names=0
            names_output=/dev/null
            ;;
    esac
    LC_ALL=C awk -v quoted="$quoted_names" '
        {
            type = substr($1, 1, 1)
            if (type != "d" && type != "-") exit 1
            name = $NF
            if (quoted) {
                start = index($0, "\"")
                if (!start || substr($0, length($0), 1) != "\"") exit 1
                name = substr($0, start + 1, length($0) - start - 1)
                # The exact allowlist below contains no names requiring escapes.
                if (name == "" || index(name, "\"") || index(name, "\\")) exit 1
            }
            last = substr(name, length(name), 1)
            if (type == "d" && last != "/") exit 1
            if (type == "-" && last == "/") exit 1
            if (quoted) print name
        }
    ' "$3" > "$names_output" || fail 'archive contains links, special files, or invalid entry types'
}
PREPARED_MARKER=.cagents-prepared-candidate-v1.json
PREPARED_MANIFEST=.cagents-prepared-manifest-v1
LOCAL_CANDIDATE_MARKER=.cagents-local-candidate-v1
LOCAL_SOURCE_MARKER=.cagents-local-source-v1
RETAINED_MARKER=.cagents-retained-candidate-v1.json
validate_version_members() {
    awk -v top="$1" -v installed="$2" -v prepared="$PREPARED_MARKER" -v retained="$RETAINED_MARKER" \
        -v staged="$LOCAL_CANDIDATE_MARKER" -v source="$LOCAL_SOURCE_MARKER" \
        -v local_archive="$LOCAL_STAGE_ARCHIVE_MARKER" -v local_first="$LOCAL_FIRST_INSTALL_MARKER" '
    # The CEF browser host and the Chromium runtime it loads: plain names in
    # bin/browser/ and locale packs in bin/browser/locales/. Their names
    # follow the pinned CEF distribution, so another CEF version can name
    # other files; the archive inventory admits only regular files and
    # directories.
    function browser(path,   rest) {
        if (substr(path, 1, length(top "/bin/browser/")) != top "/bin/browser/") return 0
        rest = substr(path, length(top "/bin/browser/") + 1)
        return rest == "" || rest == "locales/" ||
            (rest != "locales" && rest ~ /^[A-Za-z0-9][A-Za-z0-9._-]*$/) ||
            rest ~ /^locales\/[A-Za-z0-9][A-Za-z0-9._-]*$/
    }
    function allowed(path) {
        return path == top "/" || browser(path) ||
            path == top "/bin/" ||
            path == top "/bin/cagents" ||
            path == top "/bin/cagents-ui" ||
            path == top "/bin/cagentsd" ||
            path == top "/bin/cagents-dictate" ||
            path == top "/bin/ceditor" ||
            path == top "/bin/.cagents-ui-lease-v1" ||
            path == top "/bin/cagents-uninstall" ||
            path == top "/share/" ||
            path == top "/share/applications/" ||
            path == top "/share/applications/dev.cagents.Cagents.desktop" ||
            path == top "/share/applications/io.github.cagents.ceditor.desktop" ||
            path == top "/share/autostart/" ||
            path == top "/share/autostart/dev.cagents.Cagents.Daemon.desktop" ||
            path == top "/share/icons/" ||
            path == top "/share/icons/hicolor/" ||
            path == top "/share/icons/hicolor/scalable/" ||
            path == top "/share/icons/hicolor/scalable/apps/" ||
            path == top "/share/icons/hicolor/scalable/apps/dev.cagents.Cagents.svg" ||
            path == top "/share/icons/hicolor/scalable/apps/io.github.cagents.ceditor.svg" ||
            path == top "/share/icons/hicolor/128x128/" ||
            path == top "/share/icons/hicolor/128x128/apps/" ||
            path == top "/share/icons/hicolor/128x128/apps/dev.cagents.Cagents.png" ||
            path == top "/share/metainfo/" ||
            path == top "/share/metainfo/dev.cagents.Cagents.metainfo.xml" ||
            path == top "/share/doc/" ||
            path == top "/share/doc/cagents/" ||
            path == top "/share/doc/cagents/LICENSE" ||
            path == top "/share/doc/cagents/THIRD-PARTY-NOTICES" ||
            path == top "/share/doc/cagents/CEF-CREDITS.html" ||
            (installed && (path == top "/.deferred-owner.json" ||
                path == top "/" prepared || path == top "/" retained ||
                path == top "/" staged || path == top "/" source ||
                path == top "/" local_archive || path == top "/" local_first ||
                path == top "/.cagents-prepared-manifest-v1"))
    }
    !allowed($0) || seen[$0]++ { exit 1 }
    $0 == top "/bin/cagents" { required[1] = 1 }
    $0 == top "/bin/cagents-ui" { required[2] = 1 }
    $0 == top "/bin/cagentsd" { required[3] = 1 }
    $0 == top "/bin/.cagents-ui-lease-v1" { required[10] = 1 }
    $0 == top "/bin/cagents-uninstall" { required[4] = 1 }
    $0 == top "/share/applications/dev.cagents.Cagents.desktop" { required[5] = 1 }
    $0 == top "/share/icons/hicolor/scalable/apps/dev.cagents.Cagents.svg" { required[6] = 1 }
    $0 == top "/share/icons/hicolor/128x128/apps/dev.cagents.Cagents.png" { required[9] = 1 }
    $0 == top "/share/metainfo/dev.cagents.Cagents.metainfo.xml" { required[7] = 1 }
    $0 == top "/share/autostart/dev.cagents.Cagents.Daemon.desktop" { required[11] = 1 }
    $0 == top "/share/doc/cagents/LICENSE" { required[8] = 1 }
    # Releases from before dictation have no helper or notices; later ones
    # carry both together.
    $0 == top "/bin/cagents-dictate" { dictate = 1 }
    $0 == top "/share/doc/cagents/THIRD-PARTY-NOTICES" { notices = 1 }
    # Older releases and the browserless archive omit the editor altogether.
    $0 == top "/bin/ceditor" { editor = 1 }
    $0 == top "/share/applications/io.github.cagents.ceditor.desktop" { editor_desktop = 1 }
    $0 == top "/share/icons/hicolor/scalable/apps/io.github.cagents.ceditor.svg" { editor_icon = 1 }
    # Releases from before the CEF host, and the browserless archive, have no
    # browser/ directory; one that has it carries the host, what Chromium
    # cannot start without, and the licenses of what libcef contains. A kept
    # tree is held only to what every CEF version names alike, so a newer
    # installer still recognizes, and prunes, one from another CEF version.
    browser($0) { browser_tree = 1 }
    $0 == top "/share/doc/cagents/CEF-CREDITS.html" { browser_credits = 1 }
    $0 == top "/bin/browser/" { browser_found[1] = 1 }
    $0 == top "/bin/browser/cagents-browser" { browser_found[2] = 1 }
    $0 == top "/bin/browser/libcef.so" { browser_found[3] = 1 }
    $0 == top "/bin/browser/locales/" { browser_found[4] = 1 }
    $0 == top "/bin/browser/icudtl.dat" { browser_found[5] = 1 }
    $0 == top "/bin/browser/v8_context_snapshot.bin" { browser_found[6] = 1 }
    $0 == top "/bin/browser/resources.pak" { browser_found[7] = 1 }
    $0 == top "/bin/browser/chrome_100_percent.pak" { browser_found[8] = 1 }
    $0 == top "/bin/browser/chrome_200_percent.pak" { browser_found[9] = 1 }
    $0 == top "/bin/browser/locales/en-US.pak" { browser_found[10] = 1 }
    END {
        for (i = 1; i <= 11; i++) if (!required[i]) exit 1
        if (dictate != notices) exit 1
        if (editor != editor_desktop || editor != editor_icon) exit 1
        if (browser_tree) for (i = 1; i <= (installed ? 4 : 10); i++) if (!browser_found[i]) exit 1
        if (browser_tree != browser_credits) exit 1
    }
    '
}
prepared_marker_contents() {
    printf '{"version":1,"job":"%s","archive_sha256":"%s"}\n' "${1:-$candidate_job}" "$ACTUAL_HASH"
}
prepared_manifest_config_hash() {
    printf '%s\0%s\0%s' "$PREFIX" "$BIN_TARGET" "$EDITOR_LAUNCHER" | stdin_sha256
}
write_prepared_manifest() {
    manifest_root=$1
    manifest_out=$2
    manifest_config=$(prepared_manifest_config_hash)
    manifest_entries=$DOWNLOAD_DIR/manifest-entries
    manifest_hashes=$DOWNLOAD_DIR/manifest-hashes
    find "$manifest_root" -mindepth 0 -printf '%y %m %P\n' | LC_ALL=C sort > "$manifest_entries" \
        || fail 'could not list prepared candidate entries'
    (
        cd "$manifest_root" || exit 1
        if command -v sha256sum >/dev/null 2>&1; then
            find . -type f -exec sha256sum -- {} +
        else
            find . -type f -exec shasum -a 256 -- {} +
        fi
    ) > "$manifest_hashes" || fail 'could not hash prepared candidate entries'
    {
        printf '# cagents-prepared-manifest-v1\n'
        printf 'archive_sha256=%s\n' "$ACTUAL_HASH"
        printf 'config_sha256=%s\n' "$manifest_config"
        LC_ALL=C awk '
            NR == FNR {
                hash = tolower($1)
                sub(/^[0-9A-Fa-f]+[ \t]+[* ]?\.\//, "")
                hashes[$0] = hash
                next
            }
            {
                kind = $1
                mode = $2
                path = substr($0, length(kind) + length(mode) + 3)
                if (path == "") path = "."
                if (kind == "d") {
                    printf "d %s %s\n", mode, path
                } else if (kind == "f") {
                    if (!(path in hashes)) exit 1
                    printf "f %s %s %s\n", mode, hashes[path], path
                } else {
                    exit 1
                }
            }
        ' "$manifest_hashes" "$manifest_entries"
    } > "$manifest_out" || fail 'could not build prepared candidate manifest'
    chmod 0600 "$manifest_out"
    rm -f "$manifest_entries" "$manifest_hashes"
}
# Fast single-pass verification of a prepared candidate against its private
# manifest. Succeeds only when ownership, markers, member allowlist, file
# types/modes, absence of extra entries, and every file's SHA-256 match.
verify_prepared_manifest() (
    candidate_dir=$1
    owner_uid=$(id -u) || exit 1
    for dir in "$PREFIX" "$PREFIX/versions" "$candidate_dir"; do
        [ -d "$dir" ] && [ ! -L "$dir" ] \
            && [ "$(find "$dir" -maxdepth 0 -type d -uid "$owner_uid" ! -perm /022 -print 2>/dev/null)" = "$dir" ] \
            || exit 1
    done
    marker_file=$candidate_dir/$PREPARED_MARKER
    manifest_file=$candidate_dir/$PREPARED_MANIFEST
    for priv in "$marker_file" "$manifest_file"; do
        [ -f "$priv" ] && [ ! -L "$priv" ] \
            && [ "$(find "$priv" -maxdepth 0 -type f -uid "$owner_uid" -perm 0600 -links 1 -print 2>/dev/null)" = "$priv" ] \
            || exit 1
    done
    if [ -n "$PREPARED_CANDIDATE" ]; then
        [ "$(cat "$marker_file")" = "$(prepared_marker_contents "$candidate_job")" ] || exit 1
    else
        prev_job=$(sed -n 's/^{"version":1,"job":"\([0-9a-f-]*\)","archive_sha256":"[0-9a-f]*"}$/\1/p' "$marker_file")
        valid_candidate_job "$prev_job" || exit 1
        [ "$(cat "$marker_file")" = "$(prepared_marker_contents "$prev_job")" ] || exit 1
    fi
    expected_config=$(prepared_manifest_config_hash) || exit 1
    [ -n "$expected_config" ] || exit 1
    manifest_expected_entries=$DOWNLOAD_DIR/fast-expected-entries
    manifest_expected_members=$DOWNLOAD_DIR/fast-expected-members
    manifest_expected_hashes=$DOWNLOAD_DIR/fast-expected-hashes
    manifest_actual_entries=$DOWNLOAD_DIR/fast-actual-entries
    LC_ALL=C awk -v archive="$ACTUAL_HASH" -v config="$expected_config" -v top="$TOP_LEVEL" \
        -v out_entries="$manifest_expected_entries" -v out_members="$manifest_expected_members" \
        -v out_hashes="$manifest_expected_hashes" '
        NR == 1 { if ($0 != "# cagents-prepared-manifest-v1") exit 1; next }
        NR == 2 { if ($0 != "archive_sha256=" archive) exit 1; next }
        NR == 3 { if ($0 != "config_sha256=" config) exit 1; next }
        {
            if ($1 == "d" && NF == 3 && $2 ~ /^[0-7][0145][0145]$/) {
                path = $3
                print "d " $2 " " path > out_entries
                if (path == ".") print top "/" > out_members
                else print top "/" path "/" > out_members
            } else if ($1 == "f" && NF == 4 && $2 ~ /^[0-7][0145][0145]$/ && length($3) == 64 && $3 ~ /^[0-9a-f]+$/) {
                path = $4
                print "f " $2 " " path > out_entries
                print top "/" path > out_members
                printf "%s  %s\n", $3, path > out_hashes
            } else {
                exit 1
            }
        }
        END { if (NR < 4) exit 1 }
    ' "$manifest_file" || exit 1
    validate_version_members "$TOP_LEVEL" 0 < "$manifest_expected_members" || exit 1
    unsafe_entry=$(find "$candidate_dir" -xdev -mindepth 0 \
        \( ! -uid "$owner_uid" -o -perm /6022 -o -name '*
*' \) -print -quit 2>/dev/null) || exit 1
    [ -z "$unsafe_entry" ] || exit 1
    # Through a second name a file could change after this. The background
    # service gives equal files of its versions one, and changes none of them;
    # a name anywhere else is not its own.
    shared_files=$(find "$candidate_dir" -xdev -type f -links +1 -printf '%i\n' 2>/dev/null) || exit 1
    if [ -n "$shared_files" ]; then
        {
            printf '%s\n' "$shared_files"
            find "$PREFIX/versions" "$PREFIX/incoming" -xdev -type f -links +1 -printf '%i %n\n' 2>/dev/null
        } | LC_ALL=C awk '
            NF == 1 { shared[$1] = 1; next }
            { names[$1]++; links[$1] = $2 }
            END { for (file in shared) if (!names[file] || names[file] != links[file]) exit 1 }
        ' || exit 1
    fi
    find "$candidate_dir" -xdev -mindepth 0 -printf '%y %m %P\n' \
        | LC_ALL=C awk -v marker="$PREPARED_MARKER" -v manifest="$PREPARED_MANIFEST" '
            {
                kind = $1; mode = $2
                path = substr($0, length(kind) + length(mode) + 3)
                if (path == "") path = "."
                if (path == marker || path == manifest) next
                print kind " " mode " " path
            }
        ' | LC_ALL=C sort > "$manifest_actual_entries" || exit 1
    LC_ALL=C awk '
        NR == FNR { expected[++n] = $0; next }
        { actual[++m] = $0 }
        END {
            if (n != m) exit 1
            for (i = 1; i <= n; i++) if (expected[i] != actual[i]) exit 1
        }
    ' "$manifest_expected_entries" "$manifest_actual_entries" || exit 1
    (
        cd "$candidate_dir" || exit 1
        if command -v sha256sum >/dev/null 2>&1; then
            sha256sum -c --status "$manifest_expected_hashes"
        else
            shasum -a 256 -c --status "$manifest_expected_hashes"
        fi
    ) || exit 1
    rm -f "$manifest_expected_entries" "$manifest_expected_members" \
        "$manifest_expected_hashes" "$manifest_actual_entries"
)
PREPARED_FAST_VERIFIED=0
CANDIDATE_COORDINATOR=$DOWNLOAD_DIR/cagents-install-coordinator
CANDIDATE_INSPECTOR=$DOWNLOAD_DIR/cagentsd
if [ -n "$PREPARE_CANDIDATE$PREPARED_CANDIDATE" ] && [ -n "${CAGENTS_UI_UPDATE_GUARD_FD:-}" ] \
    && [ -d "$PREFIX/versions/$VERSION" ] && [ ! -L "$PREFIX/versions/$VERSION" ] \
    && verify_prepared_manifest "$PREFIX/versions/$VERSION"; then
    cp "$PREFIX/versions/$VERSION/bin/cagents" "$CANDIDATE_COORDINATOR" \
        && cp "$PREFIX/versions/$VERSION/bin/cagentsd" "$CANDIDATE_INSPECTOR" \
        && chmod 0700 "$CANDIDATE_COORDINATOR" "$CANDIDATE_INSPECTOR" \
        && PREPARED_FAST_VERIFIED=1
fi
if [ "$PREPARED_FAST_VERIFIED" -eq 0 ]; then
    write_archive_inventory "$ARCHIVE_PATH" "$ARCHIVE_LIST" "$ARCHIVE_VERBOSE"
    validate_version_members "$TOP_LEVEL" 0 < "$ARCHIVE_LIST" \
        || fail 'archive has an unexpected or incomplete entry structure'

    # Unpacking into the prefix's staging directory needs room for the release.
    # Refuse now, before anything changes, a prefix too full to take it rather
    # than fail halfway. Each entry is counted in whole 4 KiB blocks. Only GNU
    # tar's listing has a known layout; elsewhere the extraction's own error
    # stands.
    check_prefix_space() {
        [ "$quoted_names" = 1 ] || return 0
        needed_kib=$(LC_ALL=C awk '
            { kib += (int(($3 + 4095) / 4096) + 1) * 4 }
            END { printf "%d\n", kib }
        ' "$ARCHIVE_VERBOSE") || return 0
        space_directory=$PREFIX
        while [ ! -d "$space_directory" ]; do
            space_directory=${space_directory%/*}
            [ -n "$space_directory" ] || space_directory=/
        done
        available_kib=$(LC_ALL=C df -Pk -- "$space_directory" 2>/dev/null | LC_ALL=C awk 'NR == 2 { print $4 }')
        case $available_kib in
            ''|*[!0-9]*) return 0 ;;
        esac
        [ "$available_kib" -ge "$needed_kib" ] \
            || fail "cagents $VERSION needs $(((needed_kib + 1023) / 1024)) MiB free in $space_directory, which has $((available_kib / 1024)) MiB; free some space, then try again"
    }
    check_prefix_space

    # The verified candidate owns the UI launch fence before any installation
    # mutation. Re-entry reuses these downloaded assets and is authorized only by
    # the actual inherited lock, never by this environment marker alone.
    # Source-pane preflight runs the matched host beside the selected coordinator.
    # A fresh install (or an old CLI without the guard) uses this extracted pair.
    tar --no-same-owner --no-same-permissions -xzf "$ARCHIVE_PATH" \
        --strip-components=2 -C "$DOWNLOAD_DIR" -- "$TOP_LEVEL/bin/cagents" "$TOP_LEVEL/bin/cagentsd" \
        || fail 'could not extract the verified update coordinator and source inspector'
    mv -T -- "$DOWNLOAD_DIR/cagents" "$CANDIDATE_COORDINATOR" \
        || fail 'could not name the verified update coordinator'
    chmod 0700 "$CANDIDATE_COORDINATOR" "$CANDIDATE_INSPECTOR"
fi
# The kernel denies execute access to every file on a noexec mount, whatever
# its mode. Say so here: each check below would call it a missing feature.
[ -x "$CANDIDATE_COORDINATOR" ] \
    || fail "programs can't run from $TEMP_ROOT on this computer. Set TMPDIR to a folder they can run from, for example with export TMPDIR=\"\$HOME\" in a terminal, then install again from that terminal; installation was not changed"
supports_install_guard() {
    [ -x "$1" ] \
        && installer_tool "$1" coordinate-install --help >/dev/null 2>&1 \
        && installer_tool "$1" verify-install-guard --help >/dev/null 2>&1 \
        && installer_tool "$1" record-deferred-install --help >/dev/null 2>&1
}
supports_stage_guard() {
    supports_install_guard "$1" || return 1
    for stage_command in coordinate-install verify-install-guard record-deferred-install; do
        stage_help=$(installer_tool "$1" "$stage_command" --help 2>/dev/null) || return 1
        printf '%s\n' "$stage_help" | awk '$1 == "--stage-only" { found = 1 } END { exit !found }' || return 1
    done
}
# The replacement's own command line reports whether it can read and convert
# the shared-model store, without starting anything.
supports_store_conversion() {
    [ -x "$1" ] \
        && installer_tool "$1" daemon store-schema --help >/dev/null 2>&1 \
        && installer_tool "$1" daemon downgrade-store --help >/dev/null 2>&1
}
supports_selected_guard() {
    if [ "$STAGE_ONLY" -eq 1 ]; then supports_stage_guard "$1"; else supports_install_guard "$1"; fi
}
# The version that `current` selects, when it is VERSION in a folder that the
# background service prepared.
SERVICE_TREE=
if [ -z "$PREPARE_CANDIDATE$PREPARED_CANDIDATE" ]; then
    selected_tree=$(readlink "$PREFIX/current" 2>/dev/null) || selected_tree=
    case $selected_tree in
        "versions/$VERSION"|versions/*/*) ;;
        versions/?*)
            [ "$(tree_version "$PREFIX/$selected_tree")" != "$VERSION" ] || SERVICE_TREE=$PREFIX/$selected_tree
            ;;
    esac
fi
if [ -n "$PREPARE_CANDIDATE$PREPARED_CANDIDATE" ]; then
    if [ -n "$PREPARE_CANDIDATE" ]; then
        supports_stage_guard "$CANDIDATE_COORDINATOR"
    else
        supports_install_guard "$CANDIDATE_COORDINATOR"
    fi \
        || fail 'the candidate cannot validate the worker application update fence'
    COORDINATOR=$CANDIDATE_COORDINATOR
elif [ -n "$SELECT_VERSION" ]; then
    # The installed builds may predate selection, and the served one may be
    # the build being withdrawn. Only this verified release coordinates it.
    supports_stage_guard "$CANDIDATE_COORDINATOR" \
        && installer_tool "$CANDIDATE_COORDINATOR" select-install --help >/dev/null 2>&1 \
        || fail 'this release cannot select an installed version; run --select with the installer of a release that supports it; installation was not changed'
    COORDINATOR=$CANDIDATE_COORDINATOR
elif [ "$STAGE_ONLY" -eq 1 ]; then
    # Staged launch routing is interpreted by this exact candidate set. An old
    # candidate cannot borrow a newer installed coordinator's staging support.
    supports_stage_guard "$CANDIDATE_COORDINATOR" \
        || fail 'this release does not support safe staging; installation was not changed'
    COORDINATOR=$CANDIDATE_COORDINATOR
elif [ -n "$SERVICE_TREE" ] || [ -e "$PREFIX/versions/$VERSION" ] || [ -L "$PREFIX/versions/$VERSION" ]; then
    # The selected version may be an unvalidated retained tree, including
    # current itself. Admission/probing executes only the authenticated archive.
    supports_install_guard "$CANDIDATE_COORDINATOR" \
        || fail 'the verified archive cannot inspect this retained installation; the existing version was preserved'
    COORDINATOR=$CANDIDATE_COORDINATOR
elif supports_selected_guard "$PREFIX/current/bin/cagents"; then
    # A newer installed coordinator also makes rollback to an older release
    # safe when that candidate predates the window-coordination commands.
    COORDINATOR=$PREFIX/current/bin/cagents
elif supports_selected_guard "$CANDIDATE_COORDINATOR"; then
    COORDINATOR=$CANDIDATE_COORDINATOR
else
    fail 'neither the installed CLI nor this release supports safe window coordination; install a current release first, then retry this version; installation was not changed'
fi
# Nothing has been changed yet. This release's own CLI asks in the terminal,
# and refuses while anything could still use the interrupted update.
settle_interrupted_update() {
    if ! installer_tool "$CANDIDATE_COORDINATOR" daemon settle-interrupted-update --help >/dev/null 2>&1; then
        [ "$SET_ASIDE_UPDATE" -eq 0 ] \
            || fail 'this release cannot set an interrupted update aside; installation was not changed'
        return 0
    fi
    set -- daemon settle-interrupted-update --prefix "$PREFIX"
    [ "$SET_ASIDE_UPDATE" -eq 0 ] || set -- "$@" --yes
    [ "$IGNORE_RUNNING_AGENTS" -eq 0 ] || set -- "$@" --ignore-running-agents
    INTERRUPTED_UPDATE=$(installer_tool "$CANDIDATE_COORDINATOR" "$@") || exit 1
}
# Numbers only. The checks of an ordinary installation know the other versions.
newer_release() {
    LC_ALL=C awk -v new="$1" -v old="$2" '
        BEGIN {
            release = "^[0-9]+[.][0-9]+[.][0-9]+$"
            if (new !~ release || old !~ release) exit 1
            split(new, n, "[.]")
            split(old, o, "[.]")
            for (i = 1; i <= 3; i++) if (n[i] + 0 != o[i] + 0) exit !(n[i] + 0 > o[i] + 0)
            exit 1
        }
    '
}
# Whether an older cagents is running that this release can update by itself.
updates_running_version() {
    [ "$STAGE_ONLY" -eq 0 ] && [ "$RESTART_DAEMON" -eq 0 ] \
        && [ -x "$PREFIX/current/bin/cagents" ] \
        && installer_tool "$CANDIDATE_COORDINATOR" update --help >/dev/null 2>&1 \
        && supports_stage_guard "$CANDIDATE_COORDINATOR" || return 1
    installed_release=$(installer_tool "$PREFIX/current/bin/cagents" --version 2>/dev/null) || return 1
    newer_release "$VERSION" "${installed_release#cagents }" || return 1
    read_daemon_status "$PREFIX/current/bin/cagents"
    [ "$DAEMON_STATUS" = running ]
}
# The version in use is the one to install, and nothing is left to finish.
is_installed() {
    [ "$(readlink "$PREFIX/current" 2>/dev/null || :)" = "versions/$VERSION" ] || return 1
    for unfinished in "$PREPARED_MARKER" "$RETAINED_MARKER" "$LOCAL_CANDIDATE_MARKER" "$LOCAL_FIRST_INSTALL_MARKER"; do
        [ ! -e "$PREFIX/current/$unfinished" ] && [ ! -L "$PREFIX/current/$unfinished" ] || return 1
    done
    [ "$(installer_tool "$PREFIX/current/bin/cagents" --version 2>/dev/null)" = "cagents $VERSION" ]
}
# The application's updater holds this lock from its first step to its last.
is_updating() {
    [ -f "$PREFIX/.update/lock" ] && [ ! -L "$PREFIX/.update/lock" ] || return 1
    update_lock=0
    flock -n "$PREFIX/.update/lock" true || update_lock=$?
    [ "$update_lock" -eq 1 ]
}
if [ -n "${CAGENTS_UI_UPDATE_GUARD_FD:-}" ]; then
    # Where it is free, unpacking comes first.
    [ "$LAUNCH_FENCE_FREE" -eq 1 ] || hold_launch_fence
    # AppRun compared the installed version before raising its window. Check
    # the exact selection again under the install guard before staging files.
    if [ -n "$APPIMAGE_CURRENT" ]; then
        if [ "$APPIMAGE_CURRENT" = - ]; then
            [ ! -e "$PREFIX/current" ] && [ ! -L "$PREFIX/current" ] \
                || fail 'the installed version changed; open the AppImage again'
        else
            [ "$(readlink "$PREFIX/current" 2>/dev/null || :)" = "$APPIMAGE_CURRENT" ] \
                || fail 'the installed version changed; open the AppImage again'
        fi
    fi
else
    INSTALLER_SOURCE=$0
    if [ ! -f "$INSTALLER_SOURCE" ] || [ ! -r "$INSTALLER_SOURCE" ]; then
        # A stdin invocation has no script to re-enter. Only the same selected
        # release's verified installer may substitute for it; local archives
        # never cause an unexpected network fetch.
        [ -z "$LOCAL_ARCHIVE" ] \
            || fail 'save install.sh to a file and run sh /path/to/install.sh with the same options; stdin cannot be coordinated with a local archive'
        INSTALLER_SOURCE=$DOWNLOAD_DIR/install.sh
        download_release_asset install.sh "$INSTALLER_SOURCE"
        INSTALLER_HASH=$(awk '
            $2 == "install.sh" { count++; hash = tolower($1) }
            END { if (count != 1) exit 1; print hash }
        ' "$CHECKSUMS_PATH") || fail 'SHA256SUMS does not identify this release installer'
        INSTALLER_ACTUAL=$(file_sha256 "$INSTALLER_SOURCE")
        [ "$INSTALLER_ACTUAL" = "$INSTALLER_HASH" ] || fail 'installer SHA-256 verification failed'
    fi
    # The installed coordinator can be older than the release it installs, so
    # this release looks for an interrupted update before that one starts.
    # An application's updater holds the fence and never gets here.
    INTERRUPTED_UPDATE=
    if [ "$STAGE_ONLY" -eq 0 ]; then
        settle_interrupted_update
        ! is_installed || fail "cagents $VERSION is already installed at $PREFIX"
    fi
    # What runs is updated by the new version's own command, which closes the
    # windows and replaces the background service at one go. Until then the
    # installed version stays the one in use, and this only puts the new one
    # beside it.
    UPDATE_RUNNING=0
    if updates_running_version; then
        ! is_updating \
            || fail 'cagents is already being updated. Let that update finish, or cancel it in cagents, then run this again.'
        UPDATE_RUNNING=1
        STAGE_ONLY=1
        STAGE_FOR_UPGRADE=1
        COORDINATOR=$CANDIDATE_COORDINATOR
        printf 'Installing cagents %s\n' "$VERSION"
    fi
    set -- --version "$VERSION" --prefix "$PREFIX"
    if [ "$STAGE_FOR_UPGRADE" -eq 1 ]; then
        set -- "$@" --stage-for-upgrade
    elif [ "$STAGE_ONLY" -eq 1 ]; then
        set -- "$@" --stage-only
    fi
    [ -z "$APPIMAGE_CURRENT" ] || set -- "$@" --appimage-current "$APPIMAGE_CURRENT"
    [ -z "$SELECT_VERSION" ] || set -- "$@" --select "$SELECT_VERSION"
    [ "$RESTART_DAEMON" -eq 0 ] || set -- "$@" --restart-daemon
    [ "$REQUIRE_EMPTY_DAEMON" -eq 0 ] || set -- "$@" --require-empty-daemon
    case $RELAUNCH_AGENTS in
        1) set -- "$@" --relaunch-agents ;;
        0) set -- "$@" --no-relaunch-agents ;;
    esac
    # Keep the downloaded assets until the coordinator finishes cancellation
    # and window relaunch. A signal interrupts wait, so retry it after forwarding.
    COORDINATOR_PID=
    COORDINATOR_INTERRUPTED=0
    INSTALL_CANCELLED=0
    trap 'COORDINATOR_INTERRUPTED=1; INSTALL_CANCELLED=1; if [ -n "$COORDINATOR_PID" ]; then kill -TERM "$COORDINATOR_PID" 2>/dev/null || :; fi' HUP INT TERM
    if [ "$STAGE_ONLY" -eq 1 ]; then
        set -- --stage-only --prefix "$PREFIX" --installer "$INSTALLER_SOURCE" -- "$@"
    else
        set -- --prefix "$PREFIX" --installer "$INSTALLER_SOURCE" -- "$@"
    fi
    # The background PID must be the coordinator itself. Calling a function
    # whose body is a subshell would leave an intermediate shell as $!, so
    # cancellation could kill the waiter while its installer kept running.
    (
        if [ "${CAGENTS_DAEMON_LEASE_FD:-}" = 3 ]; then exec 3<&-; fi
        unset CAGENTS_DAEMON_LEASE_FD
        installer_drop_recovery
        export CAGENTS_ARCHIVE=$ARCHIVE_PATH CAGENTS_CHECKSUMS=$CHECKSUMS_PATH
        # How a stage is applied is no news to somebody whose update goes on.
        [ "$UPDATE_RUNNING" -eq 0 ] || exec >/dev/null
        exec "$COORDINATOR" coordinate-install "$@"
    ) &
    COORDINATOR_PID=$!
    if [ "$COORDINATOR_INTERRUPTED" -eq 1 ]; then
        kill -TERM "$COORDINATOR_PID" 2>/dev/null || :
    fi
    while :; do
        COORDINATOR_INTERRUPTED=0
        if wait "$COORDINATOR_PID"; then COORDINATOR_STATUS=0; else COORDINATOR_STATUS=$?; fi
        [ "$COORDINATOR_INTERRUPTED" -eq 1 ] || break
    done
    COORDINATOR_PID=
    if [ "$COORDINATOR_STATUS" -eq 0 ] && [ "$UPDATE_RUNNING" -eq 1 ]; then
        # Its result counts, also after a signal that came too late to cancel.
        trap : HUP INT TERM
        [ "$INSTALL_CANCELLED" -eq 0 ] || exit 1
        # What it may have to ask is answered in the terminal, not in the pipe
        # this script came through.
        if [ ! -t 0 ] && (: </dev/tty) 2>/dev/null; then
            installer_tool "$PREFIX/versions/$VERSION/bin/cagents" update "$VERSION" </dev/tty || COORDINATOR_STATUS=$?
        else
            installer_tool "$PREFIX/versions/$VERSION/bin/cagents" update "$VERSION" || COORDINATOR_STATUS=$?
        fi
    fi
    trap 'exit 1' HUP INT TERM
    if [ "$COORDINATOR_STATUS" -ne 0 ] && [ "$INTERRUPTED_UPDATE" = set-aside ]; then
        printf '%s: %s\n' "$PROGRAM" 'the update that was interrupted before stays set aside; your chats are kept' >&2
    fi
    exit "$COORDINATOR_STATUS"
fi

refresh_launcher_caches() {
    if command -v gtk-update-icon-cache >/dev/null 2>&1; then
        gtk-update-icon-cache --force --ignore-theme-index "$DATA_HOME/icons/hicolor" >/dev/null 2>&1 || :
    fi
    if command -v update-desktop-database >/dev/null 2>&1; then
        update-desktop-database "$DATA_HOME/applications" >/dev/null 2>&1 || :
    fi
}

refresh_desktop_link() {
    if [ -L "$1" ] && [ "$(readlink "$1" 2>/dev/null || :)" = "$2" ]; then
        # Refresh directory watchers after switching the version target.
        ln -snf "$2" "$1"
    fi
}

# Prints the versions below $1 that some process runs from, as |VERSION|VERSION|.
# One find lists every process's executable, rather than a readlink each: a busy
# desktop runs a thousand processes. Fails if a process of user $2 that may be
# one of ours hides its executable, or if the scan misses this installer itself:
# then any version may be in use.
versions_in_use() {
    find /proc -mindepth 2 -maxdepth 2 -path '/proc/[0-9]*/exe' -printf '%h\t%l\n' 2>/dev/null |
        CAGENTS_RETENTION_VERSIONS_ROOT=$1 CAGENTS_RETENTION_SELF=/proc/$$ \
            CAGENTS_RETENTION_UID=$2 awk -F '\t' '
        BEGIN { root = ENVIRON["CAGENTS_RETENTION_VERSIONS_ROOT"] "/"; versions = "|" }
        $1 == ENVIRON["CAGENTS_RETENTION_SELF"] { listed = 1 }
        {
            image = substr($0, length($1) + 2)
            if (image != "") {
                if (index(image, root) == 1) {
                    rest = substr(image, length(root) + 1)
                    slash = index(rest, "/")
                    if (slash) versions = versions substr(rest, 1, slash - 1) "|"
                }
                next
            }
            # A non-dumpable process can hide exe from its own user. Its status
            # still reports credentials, the kernel executable name and its
            # memory. One without memory is past running anything: it is ending.
            status = $1 "/status"
            owned = running = candidate = 0
            while ((getline line < status) > 0) {
                split(line, field, /[ \t]+/)
                if (field[1] == "Uid:") owned = (field[3] == ENVIRON["CAGENTS_RETENTION_UID"])
                if (field[1] == "VmSize:") running = 1
                if (field[1] == "Name:") candidate = (field[2] == "ceditor" || field[2] ~ /^cagents(d|-ui|-dictate|-browser|-uninsta)?$/)
            }
            close(status)
            if (owned && running && candidate) hidden = 1
        }
        END { if (hidden || !listed) exit 1; print versions }
    '
}

# Run only after a verified publication, while still holding the launch fence.
# `current` also serves a staged release. Keep the actual replaced tree and
# the owner's matched set even if its daemon exited during this installation.
prune_installed_versions() (
    [ ! -L "$PREFIX/versions" ] && [ -e /proc/$$/exe ] || exit 0
    versions_root=$(cd "$PREFIX/versions" && pwd -P) || exit 0
    owner_uid=$(id -u) || exit 0
    [ "$(find "$versions_root" -maxdepth 0 -uid "$owner_uid" ! -perm /022 -print)" = "$versions_root" ] || exit 0
    # A bind mount can alias another tree on the same filesystem. Require an
    # ordinary directory layout before considering recursive removal.
    CAGENTS_RETENTION_VERSIONS_ROOT=$versions_root awk '
        BEGIN {
            root = ENVIRON["CAGENTS_RETENTION_VERSIONS_ROOT"] "/"
            escaped[" "] = "\\040"
            escaped["\t"] = "\\011"
            escaped["\n"] = "\\012"
            escaped["\\"] = "\\134"
            for (i = 1; i <= length(root); i++) {
                ch = substr(root, i, 1)
                prefix = prefix (ch in escaped ? escaped[ch] : ch)
            }
        }
        index($5, prefix) == 1 { exit 1 }
    ' /proc/self/mountinfo || exit 0
    previous_root=
    if [ -n "$PREVIOUS_VERSION_DIR" ]; then
        previous_root=$(readlink -f -- "$PREVIOUS_VERSION_DIR") || exit 0
        # A retry can verify the same already selected tree. It has no new
        # rollback target, so preserve the versions the last switch kept.
        [ -d "$previous_root" ] && [ "$previous_root" != "$versions_root/$VERSION" ] || exit 0
    fi
    expected_current=versions/$VERSION
    rollback_root=
    if [ "$STAGE_FOR_UPGRADE" -eq 1 ] && [ "$HAD_CURRENT" -eq 1 ]; then
        # A cancelled stage must keep the serving version's rollback tree.
        # Older installations do not record it, so wait for the next install
        # once a local publication names the exact predecessor.
        last_source=$previous_root/$LOCAL_SOURCE_MARKER
        [ "$(find "$last_source" -maxdepth 0 -type f -uid "$owner_uid" -perm 0600 -print 2>/dev/null)" = "$last_source" ] || exit 0
        rollback_version=$(cat "$last_source") || exit 0
        case $rollback_version in
            ''|[!0-9]*|*..*|*[!0-9A-Za-z.+~-]*) exit 0 ;;
        esac
        rollback_root=$versions_root/$rollback_version
        expected_current=$PREVIOUS_CURRENT_TARGET
    fi
    owner_root=
    if [ -n "${CAGENTS_INSTALL_OWNER_CLI:-}" ]; then
        owner_root=$(readlink -f -- "${CAGENTS_INSTALL_OWNER_CLI%/bin/cagents}") || exit 0
    fi
    in_use=$(versions_in_use "$versions_root" "$owner_uid") || exit 0
    for old_tree in "$versions_root"/[0-9]*; do
        name=${old_tree##*/}
        case $name in
            "$VERSION"|*..*|*[!0-9A-Za-z.+~-]*) continue ;;
        esac
        case $in_use in *"|$name|"*) continue ;; esac
        [ "$old_tree" != "$previous_root" ] && [ "$old_tree" != "$owner_root" ] \
            && [ "$old_tree" != "$rollback_root" ] || continue
        [ -d "$old_tree" ] && [ ! -L "$old_tree" ] || continue
        # The background service deletes those it made, once nothing needs them.
        [ ! -e "$old_tree/.cagents-files.json" ] && [ ! -L "$old_tree/.cagents-files.json" ] || continue
        [ "$(find "$old_tree" -maxdepth 0 -uid "$owner_uid" ! -perm /022 -print)" = "$old_tree" ] || continue

        # Keep private retry candidates for two weeks. A reviewed worker with
        # an inherited daemon lease still owns recovery even after its inner
        # installer commits, so leave marked trees to a later standalone pass.
        for marker in "$old_tree/$PREPARED_MARKER" "$old_tree/$RETAINED_MARKER" "$old_tree/$LOCAL_CANDIDATE_MARKER"; do
            [ -e "$marker" ] || [ -L "$marker" ] || continue
            if [ -n "${CAGENTS_DAEMON_LEASE_FD:-}" ] || \
                [ "$(find "$marker" -maxdepth 0 -type f -mtime +13 -print)" != "$marker" ]; then
                continue 2
            fi
        done

        # Match the release footprint before removing a tree. Unexpected files,
        # links and foreign-owned contents are outside this policy.
        find "$old_tree" -xdev -mindepth 1 \
            \( ! -uid "$owner_uid" -o -name '*
*' \) -printf 'unknown\n' \
            -o -type d -printf "$name/%P/\n" -o -type f -printf "$name/%P\n" \
            -o -printf 'unknown\n' > "$DOWNLOAD_DIR/retention-members" || continue
        validate_version_members "$name" 1 < "$DOWNLOAD_DIR/retention-members" || continue
        [ "$(readlink "$PREFIX/current" 2>/dev/null)" = "$expected_current" ] || exit 0
        ! [ "$PREFIX/previous" -ef "$old_tree" ] && ! [ "$PREFIX/next" -ef "$old_tree" ] || continue
        rm -rf --one-file-system -- "$old_tree" || \
            printf '%s: could not prune old version at %s\n' "$PROGRAM" "$old_tree" >&2
    done
    exit 0
)

prepare_link_parent() {
    link_directory=${1%/*}
    mkdir -p "$link_directory" || fail "cannot create link directory $link_directory"
    [ -d "$link_directory" ] || fail "link parent is not a directory: $link_directory"
}

# The ownership marker stays compatible with earlier uninstallers. The
# optional third line versions the launcher implementation independently.
editor_launcher_version() (
    is_managed_editor_launcher "$1" || exit 1
    version=$(sed -n '3s/^# cagents ceditor launcher revision //p; 3q' "$1") || exit 1
    case $version in ''|0*|*[!0-9]*) version=1 ;; esac
    [ "${#version}" -le 9 ] || exit 1
    printf '%s\n' "$version"
)

prepare_editor_launchers() {
    if [ -e "$EDITOR_LAUNCHER" ] || [ -L "$EDITOR_LAUNCHER" ]; then
        is_managed_editor_launcher "$EDITOR_LAUNCHER" && [ -x "$EDITOR_LAUNCHER" ] \
            || fail "refusing to replace existing file $EDITOR_LAUNCHER"
    fi
    prepare_link_parent "$EDITOR_BIN_LINK"
    prepare_link_parent "$EDITOR_DESKTOP_LINK"
    prepare_link_parent "$EDITOR_ICON_LINK"
}

publish_editor_launchers() {
    editor_launcher_installed=$(editor_launcher_version "$EDITOR_LAUNCHER" || printf '0')
    if [ "$editor_launcher_installed" -lt "$EDITOR_LAUNCHER_VERSION" ]; then
        EDITOR_LAUNCHER_TEMP=$(mktemp "$PREFIX/.ceditor-launcher.XXXXXX")
        # Keep this indirection across current switches, including a rollback
        # to a release from before the editor was bundled.
        cat > "$EDITOR_LAUNCHER_TEMP" <<'CAGENTS_CEDITOR_LAUNCHER'
#!/bin/sh
# cagents managed ceditor launcher v1
# cagents ceditor launcher revision 2
launcher=$(readlink -f -- "$0") || exit 1
editor=${launcher%/*}/current/bin/ceditor
source_build=$HOME/.local/lib/ceditor/current
if { [ -f "$source_build/.prefer-source" ] || [ ! -x "$editor" ]; } \
    && [ -x "$source_build/bin/ceditor" ] \
    && [ "$(cat "$source_build/bin/.ceditor-companions" 2>/dev/null)" = 'ceditor companions v1' ]; then
    exec "$source_build/bin/ceditor" "$@"
fi
if [ -x "$editor" ]; then exec "$editor" "$@"; fi
printf '%s\n' 'ceditor is unavailable in the selected cagents release' >&2
exit 1
CAGENTS_CEDITOR_LAUNCHER
        chmod 0755 "$EDITOR_LAUNCHER_TEMP"
        if [ "$editor_launcher_installed" -eq 0 ]; then
            EDITOR_LAUNCHER_CREATED=1
            ln -T "$EDITOR_LAUNCHER_TEMP" "$EDITOR_LAUNCHER" \
                || fail "cannot publish $EDITOR_LAUNCHER"
        else
            ln -T "$EDITOR_LAUNCHER" "$EDITOR_LAUNCHER_TEMP.previous" \
                && [ "$(editor_launcher_version "$EDITOR_LAUNCHER_TEMP.previous")" = "$editor_launcher_installed" ] \
                && ln -T "$EDITOR_LAUNCHER_TEMP" "$EDITOR_LAUNCHER_TEMP.next" \
                && [ ! -L "$EDITOR_LAUNCHER" ] && [ "$EDITOR_LAUNCHER" -ef "$EDITOR_LAUNCHER_TEMP.previous" ] \
                && mv -fT "$EDITOR_LAUNCHER_TEMP.next" "$EDITOR_LAUNCHER" \
                || fail "cannot replace $EDITOR_LAUNCHER"
        fi
    fi

    if [ -L "$EDITOR_BIN_LINK" ] && [ "$(readlink "$EDITOR_BIN_LINK")" = "$LEGACY_EDITOR_LINK" ] \
        && [ ! -f "$HOME/.local/lib/ceditor/current/.prefer-source" ]; then
        EDITOR_BIN_LINK_MIGRATED=1
        replace_editor_bin_link "$LEGACY_EDITOR_LINK" "$EDITOR_LAUNCHER" \
            || fail "cannot migrate $EDITOR_BIN_LINK"
        remove_editor_link_temp
    elif [ ! -e "$EDITOR_BIN_LINK" ] && [ ! -L "$EDITOR_BIN_LINK" ]; then
        EDITOR_BIN_LINK_CREATED=1
        ln -sT "$EDITOR_LAUNCHER" "$EDITOR_BIN_LINK" || fail "cannot create $EDITOR_BIN_LINK"
    fi

    # Existing source installs own copies of these files. Keep them so their
    # menu entry and icon still work if the selected bundle has no editor.
    editor_desktop_target=$PREFIX/current/$EDITOR_DESKTOP_MEMBER
    if [ ! -e "$EDITOR_DESKTOP_LINK" ] && [ ! -L "$EDITOR_DESKTOP_LINK" ]; then
        EDITOR_DESKTOP_LINK_CREATED=1
        ln -sT "$editor_desktop_target" "$EDITOR_DESKTOP_LINK" || fail "cannot create $EDITOR_DESKTOP_LINK"
    else
        refresh_desktop_link "$EDITOR_DESKTOP_LINK" "$editor_desktop_target" \
            || fail "cannot refresh $EDITOR_DESKTOP_LINK"
    fi
    if [ ! -e "$EDITOR_ICON_LINK" ] && [ ! -L "$EDITOR_ICON_LINK" ]; then
        EDITOR_ICON_LINK_CREATED=1
        ln -sT "$PREFIX/current/$EDITOR_ICON_MEMBER" "$EDITOR_ICON_LINK" || fail "cannot create $EDITOR_ICON_LINK"
    fi
}

if [ -n "$SELECT_VERSION" ]; then
    # The coordinator switches current under the held launch fence and staging
    # ownership checks, to a complete version already installed in this prefix.
    [ ! -L "$PREFIX" ] || fail "refusing to install through symlink $PREFIX"
    [ -L "$PREFIX/current" ] || fail "no installed version to select from at $PREFIX"
    selected_root=$PREFIX/versions/$(version_folder "$SELECT_VERSION")
    if [ -x "$selected_root/bin/ceditor" ]; then
        prepare_editor_launchers
        publish_editor_launchers
    fi
    SELECTED_FROM=$(readlink "$PREFIX/current") || fail "cannot inspect $PREFIX/current"
    "$COORDINATOR" select-install --prefix "$PREFIX" \
        --version-root "$selected_root" \
        --expect-current "$SELECTED_FROM" >/dev/null \
        || fail "version $SELECT_VERSION was not selected"
    TRANSACTION_COMMITTED=1
    refresh_desktop_link "$DESKTOP_LINK" "$DESKTOP_TARGET" || :
    if [ -x "$PREFIX/current/bin/ceditor" ]; then
        refresh_desktop_link "$EDITOR_DESKTOP_LINK" "$PREFIX/current/$EDITOR_DESKTOP_MEMBER" || :
    else
        remove_editor_launchers || :
    fi
    refresh_launcher_caches
    printf 'Serving installed cagents %s; running windows and the background service were preserved. Windows offer an update only while it differs from the version they run.\n' "$SELECT_VERSION"
    exit 0
fi

if [ -L "$PREFIX" ]; then
    fail "refusing to install through symlink $PREFIX"
fi
if [ -e "$PREFIX" ] && [ ! -d "$PREFIX" ]; then
    fail "installation root is not a directory: $PREFIX"
fi
install_root_marker_bytes() {
    # Read one bounded snapshot that preserves every byte, including the
    # newline. A concurrent write can extend a prefix while we read it.
    od -An -v -tx1 -w"$marker_limit" -N "$marker_limit" "$@"
}

install_root_marker_published() {
    [ -f "$marker" ] && [ ! -L "$marker" ] || return 1
    published_bytes=$(install_root_marker_bytes "$marker") || return 1
    [ "$published_bytes" = "$marker_expected" ]
}

private_install_directory() {
    [ "$(find "$1" -maxdepth 0 -type d -uid "$marker_uid" ! -perm /022 -print 2>/dev/null)" = "$1" ]
}

recoverable_install_root_marker() {
    [ "$(find "$1" -maxdepth 0 -type f -uid "$marker_uid" -links 1 -perm 0600 -print)" = "$1" ] \
        || return 1
    partial_bytes=$(install_root_marker_bytes "$1" 2>/dev/null) || return 1
    case "$marker_expected" in "$partial_bytes"*) return 0 ;; esac
    return 1
}

legacy_install_root_marker() {
    recoverable_install_root_marker "$marker" || return 1
    # Older installers ignored the final newline and could publish a version
    # while leaving the interrupted marker in place. Repair those bytes only
    # when the prefix still selects a complete, privately owned version.
    [ "$partial_bytes" = "$marker_without_newline" ] || return 1
    [ -L "$PREFIX/current" ] || return 1
    marker_selection=$(readlink "$PREFIX/current") || return 1
    case $marker_selection in versions/[0-9]*) ;; *) return 1 ;; esac
    case ${marker_selection#versions/} in *..*|*[!0-9A-Za-z.+~-]*) return 1 ;; esac
    marker_version_root=$PREFIX/$marker_selection
    for marker_directory in "$PREFIX/versions" "$marker_version_root" "$marker_version_root/bin"; do
        private_install_directory "$marker_directory" || return 1
    done
    [ "$PREFIX/current" -ef "$marker_version_root" ] || return 1
    for marker_binary in cagents cagentsd cagents-ui; do
        marker_program=$marker_version_root/bin/$marker_binary
        [ -x "$marker_program" ] && [ "$(find "$marker_program" -maxdepth 0 \
            -type f -uid "$marker_uid" ! -perm /022 -print 2>/dev/null)" = "$marker_program" ] || return 1
    done
}

publish_install_root_marker() {
    if [ -e "$marker" ] || [ -L "$marker" ]; then
        [ -f "$marker" ] && [ ! -L "$marker" ] || fail "unsafe installation marker at $PREFIX"
        if install_root_marker_published; then return 0; fi
        recoverable_install_root_marker "$marker" || fail "unrecognized installation marker at $PREFIX"
    fi
    mkdir -p "$PREFIX" || fail "cannot create the installation directory at $PREFIX"
    private_install_directory "$PREFIX" || fail 'refusing to initialize an installation marker in a directory you do not privately own'
    entries=$(find "$PREFIX" -mindepth 1 -maxdepth 1 \
        ! -name "${marker##*/}" ! -name "${marker##*/}.pending.$marker_suffix" -print -quit) \
        || fail "cannot inspect $PREFIX"
    if [ -n "$entries" ] && ! legacy_install_root_marker; then
        # Another installer may have published the marker and begun staging.
        install_root_marker_published || fail "refusing to use non-empty unowned directory $PREFIX"
        return 0
    fi
    for pending in "$marker".pending.$marker_suffix; do
        [ -e "$pending" ] || [ -L "$pending" ] || continue
        if ! recoverable_install_root_marker "$pending"; then
            [ ! -e "$pending" ] && [ ! -L "$pending" ] \
                || fail "unsafe pending installation marker at $PREFIX"
        fi
    done
    # Each installer writes its own temporary file on the prefix's volume.
    marker_temp=$(mktemp "$marker.pending.XXXXXX") || fail "cannot stage the installation marker at $PREFIX"
    printf '%s' "$marker_text" > "$marker_temp" || fail "cannot write the installation marker at $PREFIX"
    if ! move_error=$(mv -Tf "$marker_temp" "$marker" 2>&1); then
        # A concurrent installer can collect this path after publishing.
        if [ -e "$marker_temp" ] || [ -L "$marker_temp" ] || ! install_root_marker_published; then
            [ -z "$move_error" ] || printf '%s\n' "$move_error" >&2
            fail "cannot publish the installation marker at $PREFIX"
        fi
    fi
}

prepare_install_root_marker() (
    marker=$PREFIX/.cagents-install-root
    marker_text='cagents install root
'
    marker_limit=$((${#marker_text} + 1))
    marker_expected=$(printf '%s' "$marker_text" | install_root_marker_bytes) \
        || fail 'cannot prepare installation marker bytes'
    marker_without_newline=${marker_expected% 0a}
    marker_uid=$(id -u) || fail 'cannot determine the installer user'
    alphanumeric='[0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz]'
    marker_suffix=$alphanumeric$alphanumeric$alphanumeric$alphanumeric$alphanumeric$alphanumeric
    install_root_marker_published || publish_install_root_marker

    # Once the canonical marker exists, remove only known staging residue.
    for pending in "$marker".pending.$marker_suffix; do
        [ -e "$pending" ] || continue
        private_install_directory "$PREFIX" || break
        if recoverable_install_root_marker "$pending"; then
            rm -f "$pending" || :
        fi
    done
)
prepare_install_root_marker || exit 1
if [ -L "$PREFIX/versions" ] || { [ -e "$PREFIX/versions" ] && [ ! -d "$PREFIX/versions" ]; }; then
    fail "unsafe versions path at $PREFIX"
fi
mkdir -p "$PREFIX/versions"
retained_marker_contents() {
    printf '{"version":1,"archive_sha256":"%s"}\n' "$ACTUAL_HASH"
}
appimage_first_install_receipt() {
    printf '{"version":1,"archive_sha256":"%s","appimage_first_install":true}\n' "$ACTUAL_HASH"
}
# Reclaim an unactivated, unused, privately owned candidate directory left
# behind by an earlier aborted stage/update so retries never brick permanently.
# Refuses active current targets, running executables, foreign/non-private
# paths, bind mounts, pending recovery, and directories with unexpected entries.
can_reclaim_stale_candidate() (
    stale_dir=$1
    [ "$PREPARED_FAST_VERIFIED" -eq 0 ] || exit 1
    [ "$STAGE_ONLY" -eq 0 ] && [ -z "$PREPARED_CANDIDATE" ] || exit 1
    [ -d "$stale_dir" ] && [ ! -L "$stale_dir" ] || exit 1
    [ ! -L "$PREFIX/versions" ] && [ -e /proc/$$/exe ] || exit 1
    owner_uid=$(id -u) || exit 1
    versions_root=$(cd "$PREFIX/versions" && pwd -P) || exit 1
    for dir in "$PREFIX" "$versions_root" "$stale_dir"; do
        [ "$(find "$dir" -maxdepth 0 -type d -uid "$owner_uid" ! -perm /022 -print 2>/dev/null)" = "$dir" ] || exit 1
    done
    # Never reclaim the active selection, nor what the background service
    # would start before or after it.
    for selection in current previous next; do
        [ "$(readlink "$PREFIX/$selection" 2>/dev/null || :)" != "versions/$VERSION" ] || exit 1
        ! [ "$PREFIX/$selection" -ef "$stale_dir" ] || exit 1
    done
    # Must carry at least one stage or candidate marker (never an unmarked installed tree).
    has_marker=0
    for marker_name in "$LOCAL_CANDIDATE_MARKER" "$LOCAL_STAGE_ARCHIVE_MARKER" \
        "$LOCAL_FIRST_INSTALL_MARKER" "$PREPARED_MARKER" "$RETAINED_MARKER"; do
        if [ -e "$stale_dir/$marker_name" ] || [ -L "$stale_dir/$marker_name" ]; then
            has_marker=1
            break
        fi
    done
    [ "$has_marker" -eq 1 ] || exit 1
    # Refuse bind mounts beneath versions/.
    CAGENTS_RETENTION_VERSIONS_ROOT=$versions_root awk '
        BEGIN {
            root = ENVIRON["CAGENTS_RETENTION_VERSIONS_ROOT"] "/"
            escaped[" "] = "\\040"
            escaped["\t"] = "\\011"
            escaped["\n"] = "\\012"
            escaped["\\"] = "\\134"
            for (i = 1; i <= length(root); i++) {
                ch = substr(root, i, 1)
                prefix = prefix (ch in escaped ? escaped[ch] : ch)
            }
        }
        index($5, prefix) == 1 { exit 1 }
    ' /proc/self/mountinfo || exit 1
    # Refuse if any running process executes from this version tree.
    in_use=$(versions_in_use "$versions_root" "$owner_uid") || exit 1
    case $in_use in *"|$VERSION|"*) exit 1 ;; esac
    # Only reclaim trees whose contents strictly match the known release footprint.
    find "$stale_dir" -xdev -mindepth 1 \
        \( ! -uid "$owner_uid" -o -name '*
*' \) -printf 'unknown\n' \
        -o -type d -printf "$VERSION/%P/\n" -o -type f -printf "$VERSION/%P\n" \
        -o -printf 'unknown\n' > "$DOWNLOAD_DIR/stale-candidate-members" || exit 1
    validate_version_members "$VERSION" 1 < "$DOWNLOAD_DIR/stale-candidate-members" || exit 1
)
reclaim_stale_candidate() {
    stale_dir=$1
    can_reclaim_stale_candidate "$stale_dir" || return 1
    if [ "$PENDING_RECOVERY_INSPECTED" -eq 0 ] && [ -z "${CAGENTS_DAEMON_LEASE_FD:-}" ]; then
        if ! inspect_pending_update_recovery; then
            RETAIN_RECOVERY=1
            fail 'retained recovery requires the explicit command above; the candidate and original checkpoint were preserved'
        fi
        PENDING_RECOVERY_INSPECTED=1
    fi
    rm -rf --one-file-system -- "$stale_dir" \
        || fail "could not clear stale candidate at $stale_dir"
    NEW_VERSION_DIR=
    NEW_VERSION_EXISTING=0
    NEW_VERSION_PREPARED=0
    NEW_VERSION_RETAINED=0
    NEW_VERSION_LOCAL_STAGE=0
    NEW_VERSION_LOCAL_RECEIPT=
    CANDIDATE_MARKER_MISMATCH=0
    EXISTING_INSTALLED=0
    PREPARED_FAST_VERIFIED=0
    return 0
}
# A version that appears while the launch fence is free is somebody else's. The
# check before this one is put in place finds it.
if [ "$LAUNCH_FENCE_FREE" -eq 0 ] \
    && { [ -n "$PREPARED_CANDIDATE" ] || [ -e "$PREFIX/versions/$VERSION" ] || [ -L "$PREFIX/versions/$VERSION" ]; }; then
    prepared_root=$PREFIX/versions/$VERSION
    [ -d "$prepared_root" ] && [ ! -L "$prepared_root" ] \
        || fail 'the explicitly prepared candidate is missing or unsafe'
    NEW_VERSION_DIR=$prepared_root
    NEW_VERSION_EXISTING=1
    if [ -z "$PREPARE_CANDIDATE" ] && [ -z "${CAGENTS_DAEMON_LEASE_FD:-}" ]; then
        # Only the freshly authenticated archive coordinator executes here.
        # The existing target is path data for shared recovery inspection;
        # its markers or extra files cannot hide retained Prepared recovery.
        if ! inspect_pending_update_recovery; then
            RETAIN_RECOVERY=1
            fail 'retained recovery requires the explicit command above; the candidate and original checkpoint were preserved'
        fi
        PENDING_RECOVERY_INSPECTED=1
    fi
    STALE_CANDIDATE_NEEDS_RECLAIM=0
    # Leftover local-stage markers on an unactivated version directory must not
    # permanently brick ordinary release updates when current points elsewhere.
    if [ "$STAGE_ONLY" -eq 0 ] && [ -z "$PREPARED_CANDIDATE" ]; then
        for stale_local_marker in "$LOCAL_CANDIDATE_MARKER" "$LOCAL_STAGE_ARCHIVE_MARKER" "$LOCAL_FIRST_INSTALL_MARKER"; do
            if [ -e "$prepared_root/$stale_local_marker" ] || [ -L "$prepared_root/$stale_local_marker" ]; then
                STALE_CANDIDATE_NEEDS_RECLAIM=1
                break
            fi
        done
    fi
    if [ "$STALE_CANDIDATE_NEEDS_RECLAIM" -eq 1 ] && reclaim_stale_candidate "$prepared_root"; then
        :
    else
        prepared_marker=$prepared_root/$PREPARED_MARKER
        if [ -e "$prepared_marker" ] || [ -L "$prepared_marker" ] || [ -n "$PREPARED_CANDIDATE" ]; then
            if ! { [ -f "$prepared_marker" ] && [ ! -L "$prepared_marker" ] \
                && [ "$(find "$prepared_marker" -maxdepth 0 -type f -uid "$(id -u)" -perm 0600 -print)" = "$prepared_marker" ]; }; then
                if [ -z "$PREPARED_CANDIDATE" ] && reclaim_stale_candidate "$prepared_root"; then
                    NEW_VERSION_EXISTING=0
                else
                    fail 'the prepared candidate does not match this private job and verified archive'
                fi
            fi
            if [ "$NEW_VERSION_EXISTING" -eq 1 ]; then
                if [ -z "$PREPARED_CANDIDATE" ]; then
                    # A new guarded job can adopt an unchanged, privately marked
                    # candidate. This grants no source or recovery authority.
                    previous_candidate_job=$(sed -n 's/^{"version":1,"job":"\([0-9a-f-]*\)","archive_sha256":"[0-9a-f]*"}$/\1/p' "$prepared_marker")
                    if ! valid_candidate_job "$previous_candidate_job"; then
                        if reclaim_stale_candidate "$prepared_root"; then
                            NEW_VERSION_EXISTING=0
                        else
                            fail "the previous prepared candidate marker is invalid; inspect '$prepared_root/bin/cagents' --no-start daemon status"
                        fi
                    fi
                else
                    previous_candidate_job=$candidate_job
                fi
            fi
            if [ "$NEW_VERSION_EXISTING" -eq 1 ]; then
                if [ "$(cat "$prepared_marker")" != "$(prepared_marker_contents "$previous_candidate_job")" ]; then
                    if [ -z "$PREPARED_CANDIDATE" ] && reclaim_stale_candidate "$prepared_root"; then
                        NEW_VERSION_EXISTING=0
                    else
                        [ -z "$PREPARE_CANDIDATE$PREPARED_CANDIDATE" ] \
                            || fail 'the prepared candidate does not match this private job and verified archive'
                        CANDIDATE_MARKER_MISMATCH=1
                    fi
                fi
                if [ "$NEW_VERSION_EXISTING" -eq 1 ]; then
                    NEW_VERSION_PREPARED=1
                fi
            fi
        fi
        if [ "$NEW_VERSION_EXISTING" -eq 1 ]; then
            retained_marker=$prepared_root/$RETAINED_MARKER
            if [ -e "$retained_marker" ] || [ -L "$retained_marker" ]; then
                [ -f "$retained_marker" ] && [ ! -L "$retained_marker" ] \
                    && [ "$(find "$retained_marker" -maxdepth 0 -type f -uid "$(id -u)" -perm 0600 -print)" = "$retained_marker" ] \
                    || fail 'the retained candidate does not match this verified archive'
                retained_receipt=$(cat "$retained_marker")
                if [ "$retained_receipt" = "$(appimage_first_install_receipt)" ]; then
                    case $APPIMAGE_CURRENT in
                        -|"versions/$VERSION") APPIMAGE_FIRST_INSTALL=1 ;;
                        *)
                            if [ -z "$PREPARED_CANDIDATE" ] && reclaim_stale_candidate "$prepared_root"; then
                                NEW_VERSION_EXISTING=0
                            else
                                fail 'the interrupted first AppImage install requires its original selection and verified archive'
                            fi ;;
                    esac
                    if [ "$NEW_VERSION_EXISTING" -eq 1 ]; then
                        check_local_stage_directories "$PREFIX" "$PREFIX/versions" "$prepared_root"
                    fi
                elif [ "$retained_receipt" != "$(retained_marker_contents)" ]; then
                    if [ -z "$PREPARED_CANDIDATE" ] && reclaim_stale_candidate "$prepared_root"; then
                        NEW_VERSION_EXISTING=0
                    else
                        [ -z "$PREPARE_CANDIDATE$PREPARED_CANDIDATE" ] \
                            || fail 'the retained candidate does not match this verified archive'
                        CANDIDATE_MARKER_MISMATCH=1
                    fi
                fi
                if [ "$NEW_VERSION_EXISTING" -eq 1 ]; then
                    NEW_VERSION_RETAINED=1
                fi
            fi
        fi
        if [ "$NEW_VERSION_EXISTING" -eq 1 ]; then
            local_marker=$prepared_root/$LOCAL_CANDIDATE_MARKER
            check_local_stage_archive
            if [ -e "$local_marker" ] || [ -L "$local_marker" ]; then
                [ "$STAGE_FOR_UPGRADE" -eq 1 ] && [ "$NEW_VERSION_PREPARED" -eq 0 ] \
                    && { [ "$NEW_VERSION_RETAINED" -eq 0 ] || [ -n "$NEW_VERSION_LOCAL_RECEIPT" ]; } \
                    && [ "$(find "$local_marker" -maxdepth 0 -type f -uid "$(id -u)" -perm 0600 -print)" = "$local_marker" ] \
                    || fail 'the private stage requires the local installer and its verified archive'
                NEW_VERSION_LOCAL_STAGE=1
            fi
            if [ "$NEW_VERSION_PREPARED" -eq 0 ] && [ "$NEW_VERSION_RETAINED" -eq 0 ] \
                && [ "$NEW_VERSION_LOCAL_STAGE" -eq 0 ] && [ -z "$NEW_VERSION_LOCAL_RECEIPT" ]; then
                [ -z "$PREPARE_CANDIDATE$PREPARED_CANDIDATE" ] \
                    || fail 'the prepared candidate does not match this private job and verified archive'
                EXISTING_INSTALLED=1
            fi
            NEW_VERSION_DIR=$prepared_root
            NEW_VERSION_EXISTING=1
        fi
    fi
fi
if [ -z "$PREPARE_CANDIDATE" ]; then
    if [ -e "$PREFIX/current" ] && [ ! -L "$PREFIX/current" ]; then
        fail "refusing to replace non-symlink $PREFIX/current"
    fi

    if [ -L "$PREFIX/current" ]; then
        PREVIOUS_CURRENT_TARGET=$(readlink "$PREFIX/current") \
            || fail "cannot inspect $PREFIX/current"
        HAD_CURRENT=1
        case $PREVIOUS_CURRENT_TARGET in
            /*) PREVIOUS_VERSION_DIR=$PREVIOUS_CURRENT_TARGET ;;
            *) PREVIOUS_VERSION_DIR=$PREFIX/$PREVIOUS_CURRENT_TARGET ;;
        esac
    fi
fi
if [ "$APPIMAGE_CURRENT" = "versions/$VERSION" ] && [ "$APPIMAGE_FIRST_INSTALL" -eq 0 ]; then
    fail 'there is no matching first AppImage install to finish; open the AppImage again'
fi
if [ "$STAGE_FOR_UPGRADE" -eq 1 ]; then
    if [ "$NEW_VERSION_LOCAL_RECEIPT" = "$LOCAL_FIRST_INSTALL_MARKER" ]; then
        [ "$NEW_VERSION_LOCAL_STAGE" -eq 0 ] || fail 'unsafe local stage archive receipt'
        if [ "$HAD_CURRENT" -eq 1 ]; then
            # The retry may finish publishing launchers for its own selector.
            # A different installation may have won the fence in the meantime.
            [ "$PREVIOUS_CURRENT_TARGET" = "versions/$VERSION" ] \
                || fail 'a different version is already selected; retained the first install candidate'
        fi
    elif [ "$HAD_CURRENT" -eq 0 ]; then
        [ -z "$NEW_VERSION_LOCAL_RECEIPT" ] && [ "$NEW_VERSION_LOCAL_STAGE" -eq 0 ] \
            || fail 'the private stage no longer has a selected installation'
    else
        PRIVATE_LOCAL_STAGE=1
        stage_source=$(readlink -f -- "$PREFIX/current") || fail 'cannot resolve the selected version'
        [ "${stage_source%/*}" = "$(readlink -f -- "$PREFIX/versions")" ] \
            || fail 'the selected version belongs to another installation'
    fi
fi

# Succeeds when COPY is a regular file with the same bytes as MEMBER in any of
# the given version roots, or as the background service wrote an entry. Desktop
# tools can replace a link with a copy of its target; such a copy carries no
# change of its own.
is_managed_copy() {
    managed_copy=$1
    managed_member=$2
    shift 2
    [ -f "$managed_copy" ] && [ ! -L "$managed_copy" ] || return 1
    # The first line of such an entry is the hash of the others
    # (crates/cagents-install/src/entries.rs).
    managed_mark=$(LC_ALL=C sed -n \
        '1{s/^# Kept up to date by cagents until somebody changes it: \([0-9a-f]\{64\}\)$/\1/p;q;}' \
        "$managed_copy")
    if [ -n "$managed_mark" ]; then
        [ "$(sed 1d "$managed_copy" | stdin_sha256)" = "$managed_mark" ]
        return
    fi
    managed_copy_hash=$(file_sha256 "$managed_copy")
    [ -n "$managed_copy_hash" ] || return 1
    for managed_root do
        [ -n "$managed_root" ] && [ -f "$managed_root/$managed_member" ] || continue
        [ "$(file_sha256 "$managed_root/$managed_member")" = "$managed_copy_hash" ] && return 0
    done
    return 1
}

# Refuses LINK unless it is absent, this installer's own symlink to MEMBER
# through current, or a managed copy of MEMBER from one of the version roots.
check_link_destination() {
    link=$1
    link_member=$2
    shift 2
    if [ -L "$link" ]; then
        target=$(readlink "$link") || fail "cannot inspect $link"
        # The background service keeps the desktop's entries outside of the
        # versions once it runs.
        case $target in
            "$PREFIX/current/$link_member"|"$PREFIX/entries/${link_member##*/}") ;;
            *) fail "refusing to replace unowned symlink $link" ;;
        esac
    elif [ -e "$link" ]; then
        is_managed_copy "$link" "$link_member" "$@" \
            || fail "refusing to replace existing file $link"
    fi
}

desktop_exec_escape() {
    desktop_exec_quoted=$(printf '%s' "$1" | sed \
        -e 's/\\/\\\\/g' \
        -e 's/"/\\"/g' \
        -e 's/`/\\`/g' \
        -e 's/\$/\\$/g' \
        -e 's/%/%%/g')
    # Desktop-entry string unescaping happens before Exec argument parsing.
    desktop_string_escape "$desktop_exec_quoted"
}

desktop_string_escape() {
    printf '%s\n' "$1" | sed \
        -e ':join' -e '$!{N;b join;}' \
        -e 's/\\/\\\\/g' \
        -e 's/\t/\\t/g' \
        -e 's/\r/\\r/g' \
        -e 's/\n/\\n/g'
}

desktop_exec_command() {
    # GLib checks the executable before expanding %% in Exec. Keep paths
    # containing percent signs out of that lookup and only in arguments. In
    # the menu's entries env would take one containing = for a variable.
    case $1 in
        *[%=]*) printf '%s' '/bin/sh -c "exec \\"\\$@\\"" cagents-desktop ' ;;
    esac
    printf '"%s"\n' "$(desktop_exec_escape "$1")"
}

rewrite_editor_desktop() {
    editor_desktop_file=$1
    editor_exec=$(desktop_exec_command "$EDITOR_LAUNCHER")
    editor_try_exec=$(desktop_string_escape "$EDITOR_LAUNCHER")
    {
        while IFS= read -r line || [ -n "$line" ]; do
            case $line in
                Exec=*) printf 'Exec=env CAGENTS_FROM_MENU=1 %s %%F\nTryExec=%s\n' "$editor_exec" "$editor_try_exec" ;;
                TryExec=*) ;;
                *) printf '%s\n' "$line" ;;
            esac
        done
    } < "$editor_desktop_file" > "$editor_desktop_file.rewritten" \
        || fail 'could not prepare the ceditor desktop entry'
    mv "$editor_desktop_file.rewritten" "$editor_desktop_file" \
        || fail 'could not replace the ceditor desktop entry'
}

# Whether TREE has every file of the unpacked release RELEASE unchanged.
same_release_files() (
    cd "$1" 2>/dev/null || exit 1
    find . -type f -exec sh -c '
        for file do
            [ -f "$0/$file" ] && [ ! -L "$0/$file" ] && cmp -s "$file" "$0/$file" || exit 1
            [ ! -x "$file" ] || [ -x "$0/$file" ] || exit 1
        done
    ' "$2" {} +
)

local_source=
INSTALL_STAGE=$PREFIX/.staging.$$
if [ "$PREPARED_FAST_VERIFIED" -eq 1 ]; then
    INSTALL_STAGE=
else
(umask 077 && mkdir "$INSTALL_STAGE") || fail 'could not create installation staging directory'
tar --no-same-owner --no-same-permissions -xzf "$ARCHIVE_PATH" -C "$INSTALL_STAGE" \
    || fail 'archive extraction failed'
fi
if [ -n "$SERVICE_TREE" ] && [ "$NEW_VERSION_EXISTING" -eq 0 ] \
    && same_release_files "$INSTALL_STAGE/$TOP_LEVEL" "$SERVICE_TREE"; then
    # A damaged one, or one without the window, gets the complete release
    # beside it instead.
    rm -rf "$INSTALL_STAGE"
    NEW_VERSION_DIR=$SERVICE_TREE
    NEW_VERSION_EXISTING=1
    EXISTING_INSTALLED=1
elif [ "$PREPARED_FAST_VERIFIED" -eq 0 ]; then
DESKTOP_EXEC=$(desktop_exec_command "$BIN_TARGET")
DESKTOP_TRY_EXEC=$(desktop_string_escape "$BIN_TARGET")
DESKTOP_ICON=$(desktop_string_escape "$PREFIX/current/share/icons/hicolor/scalable/apps/dev.cagents.Cagents.svg")
DESKTOP_FILE=$INSTALL_STAGE/$TOP_LEVEL/share/applications/dev.cagents.Cagents.desktop
{
    while IFS= read -r line || [ -n "$line" ]; do
        case $line in
            Exec=*) printf 'Exec=env CAGENTS_FROM_MENU=1 %s ui\n' "$DESKTOP_EXEC" ;;
            TryExec=*) printf 'TryExec=%s\n' "$DESKTOP_TRY_EXEC" ;;
            Icon=*) printf 'Icon=%s\n' "$DESKTOP_ICON" ;;
            *) printf '%s\n' "$line" ;;
        esac
    done
} < "$DESKTOP_FILE" > "$DESKTOP_FILE.rewritten" \
    || fail 'could not prepare the application desktop entry'
mv "$DESKTOP_FILE.rewritten" "$DESKTOP_FILE" \
    || fail 'could not replace the application desktop entry'
{
    printf '%s\n' \
        '[Desktop Entry]' \
        'Type=Application' \
        'Name=cagents background service' \
        'Comment=Keep cagents chats and terminals available in the system tray'
    printf 'Exec=%s daemon start\n' "$DESKTOP_EXEC"
    printf '%s\n' \
        'Terminal=false' \
        'NoDisplay=true' \
        'X-GNOME-Autostart-enabled=true'
} > "$INSTALL_STAGE/$TOP_LEVEL/share/autostart/dev.cagents.Cagents.Daemon.desktop" \
    || fail 'could not prepare the background service'\''s autostart entry'
if [ -f "$INSTALL_STAGE/$TOP_LEVEL/$EDITOR_DESKTOP_MEMBER" ]; then
    rewrite_editor_desktop "$INSTALL_STAGE/$TOP_LEVEL/$EDITOR_DESKTOP_MEMBER"
fi
chmod 0755 "$INSTALL_STAGE/$TOP_LEVEL" "$INSTALL_STAGE/$TOP_LEVEL/bin"
chmod 0755 \
    "$INSTALL_STAGE/$TOP_LEVEL/bin/cagents" \
    "$INSTALL_STAGE/$TOP_LEVEL/bin/cagents-ui" \
    "$INSTALL_STAGE/$TOP_LEVEL/bin/cagentsd" \
    "$INSTALL_STAGE/$TOP_LEVEL/bin/cagents-uninstall"
if [ -e "$INSTALL_STAGE/$TOP_LEVEL/bin/cagents-dictate" ]; then
    chmod 0755 "$INSTALL_STAGE/$TOP_LEVEL/bin/cagents-dictate"
fi
if [ -e "$INSTALL_STAGE/$TOP_LEVEL/bin/ceditor" ]; then
    chmod 0755 "$INSTALL_STAGE/$TOP_LEVEL/bin/ceditor"
fi
if [ -d "$INSTALL_STAGE/$TOP_LEVEL/bin/browser" ]; then
    # Chromium loads its libraries and data; only the host itself runs.
    find "$INSTALL_STAGE/$TOP_LEVEL/bin/browser" -type d -exec chmod 0755 {} +
    find "$INSTALL_STAGE/$TOP_LEVEL/bin/browser" -type f -exec chmod 0644 {} +
    chmod 0755 "$INSTALL_STAGE/$TOP_LEVEL/bin/browser/cagents-browser"
fi
find "$INSTALL_STAGE/$TOP_LEVEL/share" -type d -exec chmod 0755 {} +
find "$INSTALL_STAGE/$TOP_LEVEL/share" -type f -exec chmod 0644 {} +

if [ "$NEW_VERSION_EXISTING" -eq 1 ]; then
    # A standby can exit after publishing its selector and retiring the
    # stage marker. If rollback restores another selection, the archive
    # receipt permits revalidation without relying on the retired marker.
    if [ "$NEW_VERSION_LOCAL_RECEIPT" = "$LOCAL_STAGE_ARCHIVE_MARKER" ] \
        && [ "$PRIVATE_LOCAL_STAGE" -eq 1 ] && ! [ "$PREFIX/current" -ef "$NEW_VERSION_DIR" ]; then
        local_source=$LOCAL_SOURCE_MARKER
    fi
    # Compare types and permissions in a single find+awk pass, then verify
    # every regular file's SHA-256 in a single batch sha256sum invocation.
    find "$INSTALL_STAGE/$TOP_LEVEL" -mindepth 0 -printf '%y:%m %P\n' \
        | LC_ALL=C sort > "$DOWNLOAD_DIR/expected-tree" \
        || fail 'could not inspect staged release tree'
    find "$NEW_VERSION_DIR" -mindepth 0 -printf '%y:%m %P\n' \
        | LC_ALL=C sort > "$DOWNLOAD_DIR/actual-tree" \
        || fail 'the prepared candidate is incomplete'
    tree_diff=$(LC_ALL=C awk '
        NR == FNR {
            kind = $1
            path = substr($0, length(kind) + 2)
            actual[path] = kind
            next
        }
        {
            kind = $1
            path = substr($0, length(kind) + 2)
            if (!(path in actual)) { print "incomplete"; exit 0 }
            if (actual[path] != kind) { print "changed"; exit 0 }
        }
    ' "$DOWNLOAD_DIR/actual-tree" "$DOWNLOAD_DIR/expected-tree")
    case $tree_diff in
        incomplete) fail 'the prepared candidate is incomplete' ;;
        changed) fail 'the prepared candidate file types or permissions changed' ;;
    esac
    (
        cd "$INSTALL_STAGE/$TOP_LEVEL" || exit 1
        if command -v sha256sum >/dev/null 2>&1; then
            find . -type f -exec sha256sum -- {} +
        else
            find . -type f -exec shasum -a 256 -- {} +
        fi
    ) > "$DOWNLOAD_DIR/expected-hashes" || fail 'could not hash staged release files'
    (
        cd "$NEW_VERSION_DIR" || exit 1
        if command -v sha256sum >/dev/null 2>&1; then
            sha256sum -c --status "$DOWNLOAD_DIR/expected-hashes"
        else
            shasum -a 256 -c --status "$DOWNLOAD_DIR/expected-hashes"
        fi
    ) || fail 'the prepared candidate contents changed'
    # A staging run that failed or was cut short after recording its owner can
    # leave that record in a tree that isn't selected, beside the marker of the
    # run that unpacked it. It says who served then, and staging again records
    # who serves now. A selected tree still routes by its record, so that one
    # stays.
    routing_abandoned=0
    if { [ "$NEW_VERSION_RETAINED" -eq 1 ] || [ "$NEW_VERSION_PREPARED" -eq 1 ]; } \
        && [ -z "$NEW_VERSION_LOCAL_RECEIPT" ] \
        && [ "$APPIMAGE_FIRST_INSTALL" -eq 0 ] && ! [ "$PREFIX/current" -ef "$NEW_VERSION_DIR" ]; then
        routing_abandoned=1
    fi
    # Pass untrusted existing names as argv, not lines: a newline in an extra
    # name must not split it into two apparently valid archive members.
    find "$NEW_VERSION_DIR" -mindepth 1 -exec sh -c '
        prepared_root=$1 expected_root=$2 marker=$3 retained=$4 staged=$5
        local_archive=$6 local_source=$7 transient_routing=$8 manifest=$9 owner_uid=$(id -u)
        shift 9
        for actual do
            member=${actual#"$prepared_root/"}
            case "$member" in
                "$marker"|"$retained"|"$staged"|"$local_archive") continue ;;
                "$manifest")
                    [ "$(find "$actual" -maxdepth 0 -type f -uid "$owner_uid" -perm 0600 -links 1 -print)" = "$actual" ] || exit 1
                    continue ;;
                "$local_source")
                    [ "$(find "$actual" -maxdepth 0 -type f -uid "$owner_uid" -perm 0600 -links 1 -print)" = "$actual" ] || exit 1
                    continue ;;
                .deferred-owner.json)
                    [ -n "$local_archive" ] || [ "$transient_routing" -eq 1 ] || exit 1
                    [ -f "$actual" ] && [ ! -L "$actual" ] || exit 1
                    continue ;;
            esac
            [ -e "$expected_root/$member" ] || exit 1
        done
    ' cagents-prepared-tree "$NEW_VERSION_DIR" "$INSTALL_STAGE/$TOP_LEVEL" \
        "$( [ "$NEW_VERSION_PREPARED" -eq 0 ] || printf '%s' "$PREPARED_MARKER" )" \
        "$( [ "$NEW_VERSION_RETAINED" -eq 0 ] || printf '%s' "$RETAINED_MARKER" )" \
        "$( [ "$NEW_VERSION_LOCAL_STAGE" -eq 0 ] || printf '%s' "$LOCAL_CANDIDATE_MARKER" )" \
        "$NEW_VERSION_LOCAL_RECEIPT" "$local_source" "$((APPIMAGE_FIRST_INSTALL | routing_abandoned))" "$PREPARED_MANIFEST" {} + \
        || fail 'the prepared candidate contains unexpected entries'
    if [ "$routing_abandoned" -eq 1 ] && [ "$CANDIDATE_MARKER_MISMATCH" -eq 0 ]; then
        rm -f "$NEW_VERSION_DIR/.deferred-owner.json"
    fi
    rm -rf "$INSTALL_STAGE"
else
    if [ -n "$PREPARE_CANDIDATE" ]; then
        write_prepared_manifest "$INSTALL_STAGE/$TOP_LEVEL" "$DOWNLOAD_DIR/$PREPARED_MANIFEST"
        mv -T "$DOWNLOAD_DIR/$PREPARED_MANIFEST" "$INSTALL_STAGE/$TOP_LEVEL/$PREPARED_MANIFEST"
        prepared_marker_contents > "$INSTALL_STAGE/$TOP_LEVEL/$PREPARED_MARKER"
        chmod 0600 "$INSTALL_STAGE/$TOP_LEVEL/$PREPARED_MARKER"
    elif [ "$STAGE_FOR_UPGRADE" -eq 1 ]; then
        check_local_stage_directories "$PREFIX" "$PREFIX/versions"
        # Older selectors already exclude trees with the retained marker.
        # Keep it until staging is complete.
        if [ "$PRIVATE_LOCAL_STAGE" -eq 1 ]; then
            NEW_VERSION_LOCAL_RECEIPT=$LOCAL_STAGE_ARCHIVE_MARKER
        else
            NEW_VERSION_LOCAL_RECEIPT=$LOCAL_FIRST_INSTALL_MARKER
        fi
        printf '%s\n' "$ACTUAL_HASH" > "$INSTALL_STAGE/$TOP_LEVEL/$NEW_VERSION_LOCAL_RECEIPT"
        retained_marker_contents > "$INSTALL_STAGE/$TOP_LEVEL/$RETAINED_MARKER"
        sync -f "$INSTALL_STAGE" || fail 'could not durably prepare the private stage'
        NEW_VERSION_RETAINED=1
    elif [ "$APPIMAGE_CURRENT" = - ]; then
        check_local_stage_directories "$PREFIX" "$PREFIX/versions"
        # Publish the receipt with the tree, before routing or current can
        # change. Older selectors already treat this marker as unverified.
        appimage_first_install_receipt > "$INSTALL_STAGE/$TOP_LEVEL/$RETAINED_MARKER"
        sync -f "$INSTALL_STAGE" || fail 'could not durably prepare the first AppImage installation'
        APPIMAGE_FIRST_INSTALL=1
        NEW_VERSION_RETAINED=1
    else
        # Publish retry metadata with the tree. An interruption after the
        # rename can then revalidate the archive and reuse the exact files.
        retained_marker_contents > "$INSTALL_STAGE/$TOP_LEVEL/$RETAINED_MARKER"
        # Staging flushes its routing record to disk, so what allows a retry
        # has to be there before it.
        [ "$STAGE_ONLY" -eq 0 ] || sync -f "$INSTALL_STAGE" \
            || fail 'could not durably prepare the staged update'
        NEW_VERSION_RETAINED=1
    fi
    if [ "$LAUNCH_FENCE_FREE" -eq 1 ]; then
        # Most of what has to reach the disk gets there before the fence is held.
        sync -f "$INSTALL_STAGE" || fail 'could not durably prepare the new version; nothing was changed'
        NEW_VERSION_ON_DISK=1
        hold_launch_fence
        # Cleanup removes what NEW_VERSION_DIR names, so it can't name this yet.
        if [ -e "$PREFIX/versions/$VERSION" ] || [ -L "$PREFIX/versions/$VERSION" ]; then
            fail "cagents $VERSION was installed in the meantime; open cagents to use it"
        fi
    fi
    NEW_VERSION_DIR=$PREFIX/versions/$VERSION
    mv -T "$INSTALL_STAGE/$TOP_LEVEL" "$NEW_VERSION_DIR"
    rmdir "$INSTALL_STAGE"
    NEW_VERSION_FRESH=1
fi
INSTALL_STAGE=
fi
if [ -n "$PREPARE_CANDIDATE" ]; then
    if [ "$NEW_VERSION_EXISTING" -eq 1 ]; then
        PREPARED_MARKER_TEMP=$NEW_VERSION_DIR/.prepared-marker.$$
        (set -C; prepared_marker_contents > "$PREPARED_MARKER_TEMP") \
            || fail 'cannot prepare the new private candidate marker'
        chmod 0600 "$PREPARED_MARKER_TEMP"
        mv -Tf "$PREPARED_MARKER_TEMP" "$NEW_VERSION_DIR/$PREPARED_MARKER" \
            || fail 'cannot publish the new private candidate marker'
        PREPARED_MARKER_TEMP=
    fi
    # The new version has to outlast a power cut before the running one ends.
    if [ "$NEW_VERSION_ON_DISK" -eq 1 ]; then
        # Its files do already, and only their folder moved since.
        sync "$NEW_VERSION_DIR" "$PREFIX/versions"
    else
        # GNU sync -f performs syncfs: it flushes the whole tree, its private
        # marker and the folder it was put in.
        sync -f "$PREFIX/versions"
    fi || fail 'could not durably publish the recovery candidate; the source service was not changed'
    NEW_VERSION_PREPARED=1
    TRANSACTION_COMMITTED=1
    printf 'Prepared cagents %s candidate at %s; running services and launchers were preserved.\n' \
        "$VERSION" "$NEW_VERSION_DIR"
    # An installed version that would now ask, wait and maybe refuse is replaced
    # at once instead. Its updater waits for this installer meanwhile.
    if [ -n "${CAGENTS_UI_UPDATE_GUARD_FD:-}" ]; then
        taken_over=0
        installer_tool "$NEW_VERSION_DIR/bin/cagents" take-over-update "$PREPARE_CANDIDATE" \
            || taken_over=$?
        if [ "$taken_over" -ge 128 ]; then
            # Something killed it. A second run goes on from there.
            taken_over=0
            installer_tool "$NEW_VERSION_DIR/bin/cagents" take-over-update "$PREPARE_CANDIDATE" \
                || taken_over=$?
        fi
        [ "$taken_over" -lt 128 ] || fail 'the update was cut short; open cagents to start it again'
        [ "$taken_over" -eq 0 ] || fail 'the update could not be finished'
        if [ "$(readlink -f -- "$PREFIX/current")" = "$(readlink -f -- "$NEW_VERSION_DIR")" ]; then
            # The launch fence is gone, so no version is pruned here.
            rm -f "$NEW_VERSION_DIR/$PREPARED_MARKER" "$NEW_VERSION_DIR/$PREPARED_MANIFEST"
            refresh_launcher_caches
        fi
    fi
    exit 0
fi

# Before rejecting an already published version, expose any retained Prepared
# recovery through the shared owner. Never replace its original census with a
# fresh empty capture, and never call an existing version "success" by itself.
if [ "$PENDING_RECOVERY_INSPECTED" -eq 0 ] && [ -z "${CAGENTS_DAEMON_LEASE_FD:-}" ]; then
    if ! inspect_pending_update_recovery; then
        RETAIN_RECOVERY=1
        mark_retained_candidate
        fail 'retained recovery requires the explicit command above; the candidate and original checkpoint were preserved'
    fi
fi
[ "$CANDIDATE_MARKER_MISMATCH" -eq 0 ] \
    || fail "the retained candidate archive differs; the existing tree was preserved. Inspect '$NEW_VERSION_DIR/bin/cagents' --no-start daemon status"
[ "$EXISTING_INSTALLED" -eq 0 ] || fail "version $VERSION is already installed at $PREFIX; inspect '$NEW_VERSION_DIR/bin/cagents' --no-start daemon status before retrying, or run that version with a newer release's installer and --select $VERSION --stage-only (docs/daemon.md, Failure and rollback)"

# A copy at a link path is compared with the finished candidate files, so the
# rewritten desktop and autostart entries count, and with the current version.
check_link_destination "$BIN_LINK" "$BIN_MEMBER" "$NEW_VERSION_DIR" "$PREVIOUS_VERSION_DIR"
check_link_destination "$DESKTOP_LINK" "$DESKTOP_MEMBER" "$NEW_VERSION_DIR" "$PREVIOUS_VERSION_DIR"
check_link_destination "$ICON_LINK" "$ICON_MEMBER" "$NEW_VERSION_DIR" "$PREVIOUS_VERSION_DIR"
check_link_destination "$RASTER_ICON_LINK" "$RASTER_ICON_MEMBER" "$NEW_VERSION_DIR" "$PREVIOUS_VERSION_DIR"
check_link_destination "$METAINFO_LINK" "$METAINFO_MEMBER" "$NEW_VERSION_DIR" "$PREVIOUS_VERSION_DIR"
check_link_destination "$AUTOSTART_LINK" "$AUTOSTART_MEMBER" "$NEW_VERSION_DIR" "$PREVIOUS_VERSION_DIR"
prepare_link_parent "$BIN_LINK"
prepare_link_parent "$DESKTOP_LINK"
prepare_link_parent "$ICON_LINK"
prepare_link_parent "$RASTER_ICON_LINK"
prepare_link_parent "$METAINFO_LINK"
prepare_link_parent "$AUTOSTART_LINK"

# Replaces a managed copy at LINK with the link. The copy moves aside before
# it is compared, so the bytes compared are the bytes replaced, and a file that
# appears at LINK meanwhile (even a directory, hence -T) makes ln fail instead
# of being overwritten.
adopt_managed_copy() {
    adopt_member=$1
    adopt_link=$2
    adopt_kind=$3
    adopt_backup=$(link_backup_path "$adopt_link")
    [ ! -e "$adopt_backup" ] && [ ! -L "$adopt_backup" ] \
        || fail "refusing to replace existing file $adopt_link while $adopt_backup exists"
    case $adopt_kind in
        bin) BIN_LINK_ADOPTED=1 ;;
        desktop) DESKTOP_LINK_ADOPTED=1 ;;
        icon) ICON_LINK_ADOPTED=1 ;;
        raster_icon) RASTER_ICON_LINK_ADOPTED=1 ;;
        metainfo) METAINFO_LINK_ADOPTED=1 ;;
        autostart) AUTOSTART_LINK_ADOPTED=1 ;;
        *) fail 'internal error: unknown link kind' ;;
    esac
    mv -T "$adopt_link" "$adopt_backup" || fail "cannot move $adopt_link aside to replace it"
    is_managed_copy "$adopt_backup" "$adopt_member" "$NEW_VERSION_DIR" "$PREVIOUS_VERSION_DIR" \
        || fail "refusing to replace existing file $adopt_link"
    ln -sT "$PREFIX/current/$adopt_member" "$adopt_link" || fail "cannot create link $adopt_link"
    printf '%s: %s was an unchanged copy of the installed file; replaced it with a link so updates reach it\n' \
        "$PROGRAM" "$adopt_link" >&2
}

ensure_link() {
    link_member=$1
    link_path=$2
    link_kind=$3
    link_target=$PREFIX/current/$link_member
    if [ -L "$link_path" ]; then
        check_link_destination "$link_path" "$link_member"
        if [ "$link_kind" = desktop ]; then
            # Refresh directory watchers after switching the version target.
            ln -snf "$target" "$link_path" || fail "cannot refresh link $link_path"
        fi
        return
    fi
    if [ -e "$link_path" ]; then
        [ -f "$link_path" ] || fail "refusing to replace existing file $link_path"
        adopt_managed_copy "$link_member" "$link_path" "$link_kind"
        return
    fi

    case $link_kind in
        bin) BIN_LINK_CREATED=1 ;;
        desktop) DESKTOP_LINK_CREATED=1 ;;
        icon) ICON_LINK_CREATED=1 ;;
        raster_icon) RASTER_ICON_LINK_CREATED=1 ;;
        metainfo) METAINFO_LINK_CREATED=1 ;;
        autostart) AUTOSTART_LINK_CREATED=1 ;;
        *) fail 'internal error: unknown link kind' ;;
    esac
    ln -sT "$link_target" "$link_path" || fail "cannot create link $link_path"
}

PUBLISH_EDITOR=0
if [ -x "$NEW_VERSION_DIR/bin/ceditor" ] && [ "$PRIVATE_LOCAL_STAGE" -eq 0 ]; then
    prepare_editor_launchers
    PUBLISH_EDITOR=1
fi

# A reviewed worker supplies its pre-shutdown census. A standalone installer
# captures the authenticated source before it can prepare or stop that source.
if [ -n "${CAGENTS_INSTALL_CENSUS_PATH:-}" ]; then
    set -- daemon verify-update-census --census "$INSTALL_CENSUS_PATH" \
        --outcome "$INSTALL_OUTCOME_PATH"
    if [ -n "${CAGENTS_DAEMON_LEASE_FD:-}" ]; then
        # The source may already be stopped, but its private transaction and
        # source binding must still validate before accepting worker evidence.
        set -- "$@" --validate-only
    else
        # An environment path alone cannot authorize preparing a live source.
        set -- "$@" --require-original --allow-absent
    fi
    installer_tool "$CANDIDATE_COORDINATOR" "$@" >/dev/null \
        || fail 'the supplied terminal census is invalid or no longer matches the source; the service was not changed'
    CENSUS_CAPTURED=1
else
    installer_tool "$CANDIDATE_COORDINATOR" daemon capture-update-census \
        --output "$INSTALL_CENSUS_PATH" --candidate-cli "$NEW_VERSION_DIR/bin/cagents" >/dev/null \
        || fail 'cannot capture the terminal inventory; the running service was not changed'
    CENSUS_CAPTURED=1
fi
# A fresh/absent-source file install may defer its first daemon start to login.
# This discriminator is a private, authenticated absence proof, not a status
# string or merely an empty inventory. Pending recovery cannot qualify.
if [ "$STAGE_ONLY" -eq 0 ]; then
    if verify_absent_census; then
        PREUPDATE_NO_SOURCE=1
    fi
fi
OWNER_CLI=${CAGENTS_INSTALL_OWNER_CLI:-$PREFIX/current/bin/cagents}
if [ "$STAGE_ONLY" -eq 1 ]; then
    if [ "$APPIMAGE_CURRENT" = - ] && [ "$APPIMAGE_FIRST_INSTALL" -eq 0 ]; then
        # An ordinary installer may have left this verified tree before
        # selecting it. Record recovery before starting deferred publication.
        check_local_stage_directories "$PREFIX" "$PREFIX/versions" "$NEW_VERSION_DIR"
        PREPARED_MARKER_TEMP=$(mktemp "$PREFIX/.appimage-first-install.XXXXXX")
        appimage_first_install_receipt > "$PREPARED_MARKER_TEMP"
        mv -Tf "$PREPARED_MARKER_TEMP" "$NEW_VERSION_DIR/$RETAINED_MARKER"
        PREPARED_MARKER_TEMP=
        sync -f "$NEW_VERSION_DIR" || fail 'could not durably prepare the first AppImage installation'
        APPIMAGE_FIRST_INSTALL=1
        NEW_VERSION_RETAINED=1
    fi
    # Private routing is recorded in the complete candidate tree BEFORE it can
    # become current. The coordinator authenticates the unchanged live owner.
    if [ -n "$NEW_VERSION_LOCAL_RECEIPT" ] || [ "$APPIMAGE_FIRST_INSTALL" -eq 1 ]; then
        # An interrupted candidate may have left this transient routing.
        # The archive and executable tree have both passed revalidation.
        rm -f "$NEW_VERSION_DIR/.deferred-owner.json"
    fi
    installer_tool "$COORDINATOR" record-deferred-install --stage-only --prefix "$PREFIX" --version-root "$NEW_VERSION_DIR" >/dev/null \
        || fail 'cannot preserve the running owner for this staged update; installation was not changed'
    if [ "$PRIVATE_LOCAL_STAGE" -eq 1 ]; then
        # Only legacy publishes have a routing marker that permits selecting
        # them over a live source. The coordinator has received its receipt.
        rm -f "$NEW_VERSION_DIR/.deferred-owner.json"
    fi
    DAEMON_DEFERRED=1
elif [ "$HAD_CURRENT" -eq 1 ]; then
    if [ "$RESTART_DAEMON" -eq 1 ]; then
        if [ -n "${CAGENTS_DAEMON_LEASE_FD:-}" ]; then
            # The reviewed worker already checkpointed the source and holds
            # its lease. The candidate validates the exact inherited lock;
            # an environment marker alone cannot authorize skipping prepare.
            installer_lease_tool "$NEW_VERSION_DIR/bin/cagents" daemon verify-update-lease >/dev/null \
                || fail 'cannot verify that the background service is ready for the update; installation was not changed'
        else
            read_daemon_status "$OWNER_CLI"
            case $DAEMON_STATUS in
                running)
                    OLD_DAEMON_WAS_RUNNING=1
                    if [ "$REQUIRE_EMPTY_DAEMON" -eq 1 ]; then
                        stop_daemon_and_wait "$OWNER_CLI"
                        DAEMON_STOPPED_FOR_SWITCH=1
                    else
                        prepare_daemon_upgrade "$OWNER_CLI"
                    fi
                    ;;
                stopped) ;;
                *) fail 'cannot verify the installed background service'\''s status; installation was not changed' ;;
            esac
        fi
    else
        # The candidate handshake proves protocol compatibility without changing
        # the running process. Compatible updates never replace live PTYs.
        read_daemon_status "$NEW_VERSION_DIR/bin/cagents"
        if [ "$DAEMON_STATUS" = running ]; then
            case $daemon_output in
                *'"daemon_version":""'*) DAEMON_STATUS=unknown ;;
                *'"daemon_version":"'*) ;;
                *) DAEMON_STATUS=unknown ;;
            esac
        fi
        case $DAEMON_STATUS in
            running)
                OLD_DAEMON_WAS_RUNNING=1
                KEEP_COMPATIBLE_DAEMON=1
                ;;
            stopped) ;;
            *)
                read_daemon_status "$OWNER_CLI"
                case $DAEMON_STATUS in
                    running)
                        OLD_DAEMON_WAS_RUNNING=1
                        # Routing is recorded before current changes. The
                        # outer owner reopens the previous UI even if a later
                        # publication failure rolls this transaction back.
                        installer_tool "$COORDINATOR" record-deferred-install >/dev/null \
                            || fail 'cannot preserve the running application for a deferred update; installation was not changed'
                        DAEMON_DEFERRED=1
                        ;;
                    stopped) ;;
                    *) fail 'cannot verify the installed background service'\''s status; installation was not changed' ;;
                esac
                ;;
        esac
    fi
fi
# The held launch fence serializes installers. Refuse an unexpected independent
# current change instead of overwriting the version captured by this transaction.
if [ "$HAD_CURRENT" -eq 1 ]; then
    if [ ! -L "$PREFIX/current" ] || [ "$(readlink "$PREFIX/current" 2>/dev/null || :)" != "$PREVIOUS_CURRENT_TARGET" ]; then
        ROLLBACK_OK=0
        fail 'current installation changed while preparing the update; retained both version trees for recovery'
    fi
else
    if [ -e "$PREFIX/current" ] || [ -L "$PREFIX/current" ]; then
        ROLLBACK_OK=0
        fail 'current installation appeared while preparing the update; retained the candidate for recovery'
    fi
fi
# The previous daemon has stopped, so the store holds the schema it reads.
# Record it before the replacement can convert the store, so that a rollback
# can convert it back. Only a replacement whose command line offers the store
# commands is asked. Its daemon is never run directly: releases before the
# options ignore arguments and would start serving. A replacement without
# them predates every conversion, so it has nothing to undo.
if [ "$HAD_CURRENT" -eq 1 ] && [ "$DAEMON_DEFERRED" -eq 0 ] \
    && [ "$KEEP_COMPATIBLE_DAEMON" -eq 0 ] \
    && supports_store_conversion "$NEW_VERSION_DIR/bin/cagents"; then
    STORE_SCHEMA_BEFORE=$(installer_lease_tool "$NEW_VERSION_DIR/bin/cagents" daemon store-schema) \
        || fail 'cannot read the shared-model store schema; installation was not changed'
    case $STORE_SCHEMA_BEFORE in
        '') STORE_SCHEMA_BEFORE=none ;;
        *[!0-9]*) fail 'the shared-model store schema is unreadable; installation was not changed' ;;
    esac
fi
if [ "$HAD_CURRENT" -eq 0 ] || { [ "$STAGE_FOR_UPGRADE" -eq 0 ] && [ "$APPIMAGE_FIRST_INSTALL" -eq 0 ]; }; then
    CURRENT_TEMP=$PREFIX/.current.$$
    rm -f "$CURRENT_TEMP"
    ln -s "versions/$VERSION" "$CURRENT_TEMP"
    PREVIOUS_LINK=$(readlink "$PREFIX/previous" 2>/dev/null) || PREVIOUS_LINK=
    NEXT_LINK=$(readlink "$PREFIX/next" 2>/dev/null) || NEXT_LINK=
    CURRENT_SWITCHED=1
    if ! with_links_locked select_link "$CURRENT_TEMP"; then
        [ "$(readlink "$PREFIX/current" 2>/dev/null)" = "versions/$VERSION" ] || CURRENT_SWITCHED=0
        exit 1
    fi
fi

# Publish launchers only after their executable and icon targets exist. Menus
# can cache a dangling desktop link as missing until their next full rescan.
ensure_link "$BIN_MEMBER" "$BIN_LINK" bin
ensure_link "$DESKTOP_MEMBER" "$DESKTOP_LINK" desktop
ensure_link "$ICON_MEMBER" "$ICON_LINK" icon
ensure_link "$RASTER_ICON_MEMBER" "$RASTER_ICON_LINK" raster_icon
ensure_link "$METAINFO_MEMBER" "$METAINFO_LINK" metainfo
ensure_link "$AUTOSTART_MEMBER" "$AUTOSTART_LINK" autostart
[ "$PUBLISH_EDITOR" -eq 0 ] || publish_editor_launchers
# Startup exit status alone says nothing about retained terminals. Commit only
# after the candidate proves serving readiness and the captured census matches.
# The sole file-only exception is a proven absent source on an ordinary install.
if [ "$DAEMON_DEFERRED" -eq 1 ]; then
    : # The installed candidate must not try to start beside the older daemon.
elif [ "$KEEP_COMPATIBLE_DAEMON" -eq 1 ]; then
    # The source could exit at any time after the compatibility probe. We
    # did not capture its store schema, so keep this path free of startup.
    :
elif DAEMON_START_ATTEMPTED=1 && installer_start_candidate >/dev/null; then
    :
else
    if [ "$PREUPDATE_NO_SOURCE" -eq 1 ] && [ "$STAGE_ONLY" -eq 0 ]; then
        if ! verify_absent_census; then
            # Startup can create a checkpoint or another service can appear.
            # Neither may be hidden by the earlier absence or pointer rollback.
            verify_update_census >/dev/null 2>&1 || :
            TRANSACTION_COMMITTED=1
            RECOVERY_OUTCOME_SETTLED=1
            retain_recovery_evidence
            fail 'the background service did not start and absence is no longer proven; retained the selected version and recovery state'
        fi
        DAEMON_START_FAILED=1
        # Publish only file-install success, with authenticated NoSource rather
        # than Ready or recovered sessions.
        printf '%s: the command that starts the background service failed; graphical-login autostart remains enabled\n' \
            "$PROGRAM" >&2
    else
        fail 'the new background service did not start; checking rollback safety while preserving durable recovery state'
    fi
fi
if [ "$DAEMON_START_FAILED" -eq 0 ]; then
    set --
    if [ "$KEEP_COMPATIBLE_DAEMON" -eq 1 ]; then
        set -- --require-original
    fi
    if ! verify_update_census "$@"; then
        retain_recovery_evidence
        fail 'the installation did not prove that the background service and its chats and terminals are ready'
    fi
    if [ "$DAEMON_DEFERRED" -eq 0 ]; then DAEMON_STARTED=1; fi
fi
# A same-protocol update can put the previous tree back after the installer
# exits if its worker cannot reopen any windows. The first bundled editor needs
# its launchers settled even when the worker came from a pre-Ceditor release.
if [ "$STAGE_ONLY" -eq 0 ] && [ "$RESTART_DAEMON" -eq 0 ] \
    && [ -n "${CAGENTS_INSTALL_CENSUS_PATH:-}" ] && [ -z "${CAGENTS_INSTALL_RESULT_FD:-}" ] \
    && [ "$OLD_DAEMON_WAS_RUNNING" -eq 1 ] \
    && [ "$HAD_CURRENT" -eq 1 ] && [ ! -x "$PREVIOUS_VERSION_DIR/bin/ceditor" ] \
    && [ -x "$NEW_VERSION_DIR/bin/ceditor" ]; then
    installer_tool "$NEW_VERSION_DIR/bin/cagents" settle-editor-install "$PREVIOUS_VERSION_DIR" >/dev/null \
        || fail 'cannot prepare Ceditor launcher rollback'
fi
if [ "$PRIVATE_LOCAL_STAGE" -eq 1 ]; then
    # Publish readiness only after the routing and source census have settled.
    # Keep the temp file outside the candidate so an interrupted rename can't
    # invalidate the candidate's file inventory.
    [ "$(readlink "$PREFIX/current" 2>/dev/null || :)" = "$PREVIOUS_CURRENT_TARGET" ] \
        && [ "$(readlink -f -- "$PREFIX/current" 2>/dev/null || :)" = "$stage_source" ] \
        || fail 'current installation changed during private staging; retained the candidate for retry'
    write_local_stage_marker() {
        PREPARED_MARKER_TEMP=$(mktemp "$PREFIX/.local-stage.XXXXXX")
        printf '%s\n' "$1" > "$PREPARED_MARKER_TEMP"
        mv -Tf "$PREPARED_MARKER_TEMP" "$NEW_VERSION_DIR/$2" || fail 'cannot mark the staged local build'
        PREPARED_MARKER_TEMP=
    }
    if [ -z "$NEW_VERSION_LOCAL_RECEIPT" ]; then
        write_local_stage_marker "$ACTUAL_HASH" "$LOCAL_STAGE_ARCHIVE_MARKER"
    fi
    write_local_stage_marker "${stage_source##*/}" "$LOCAL_CANDIDATE_MARKER"
    sync -f "$PREFIX/versions" || fail 'could not durably stage the local build'
    if [ -n "$local_source" ]; then
        rm -f "$NEW_VERSION_DIR/$local_source" || fail 'could not remove the previous local selection marker'
    fi
elif [ "$NEW_VERSION_LOCAL_RECEIPT" = "$LOCAL_FIRST_INSTALL_MARKER" ]; then
    sync -f "$PREFIX/versions" || fail 'could not durably publish the first local installation'
elif [ "$APPIMAGE_FIRST_INSTALL" -eq 1 ]; then
    sync -f "$PREFIX" "${BIN_LINK%/*}" "${DESKTOP_LINK%/*}" "${AUTOSTART_LINK%/*}" \
        || fail 'could not durably publish the first AppImage installation'
fi
TRANSACTION_COMMITTED=1
if [ "$NEW_VERSION_RETAINED" -eq 1 ]; then
    rm -f "$NEW_VERSION_DIR/$RETAINED_MARKER"
fi
if [ "$NEW_VERSION_LOCAL_RECEIPT" = "$LOCAL_FIRST_INSTALL_MARKER" ]; then
    # The wrapper can take the already-current path once publication settles.
    rm -f "$NEW_VERSION_DIR/$LOCAL_FIRST_INSTALL_MARKER"
fi
# A published candidate is an ordinary installed tree. Markers left on a tree
# that failed or rolled back keep it from being selected without revalidation.
if [ "$NEW_VERSION_PREPARED" -eq 1 ]; then
    rm -f "$NEW_VERSION_DIR/$PREPARED_MARKER" "$NEW_VERSION_DIR/$PREPARED_MANIFEST"
elif [ -f "$NEW_VERSION_DIR/$PREPARED_MANIFEST" ] && [ ! -L "$NEW_VERSION_DIR/$PREPARED_MANIFEST" ]; then
    rm -f "$NEW_VERSION_DIR/$PREPARED_MANIFEST"
fi
prune_installed_versions
refresh_launcher_caches


if [ "$PRIVATE_LOCAL_STAGE" -eq 1 ]; then
    printf 'Staged cagents %s. Your current installation is still serving.\n' "$VERSION"
elif [ "$STAGE_FOR_UPGRADE" -eq 1 ]; then
    printf 'Installed cagents %s. The background service starts when you open cagents.\n' "$VERSION"
elif [ "$STAGE_ONLY" -eq 1 ]; then
    printf 'Staged cagents %s; existing windows and the previous service state were preserved. Run cagents update %s to switch to it.\n' "$VERSION" "$VERSION"
elif [ "$DAEMON_DEFERRED" -eq 1 ]; then
    printf 'Installed cagents %s; your chats and terminals were preserved. Run cagents update %s to finish updating.\n' "$VERSION" "$VERSION"
elif [ "$DAEMON_STARTED" -eq 1 ] && [ "$HAD_CURRENT" -eq 0 ]; then
    printf 'Installed cagents %s. Its background service starts when you log in.\n' "$VERSION"
elif [ "$DAEMON_STARTED" -eq 1 ]; then
    printf 'Installed cagents %s; the background service and your chats and terminals are ready. The background service will start at login.\n' "$VERSION"
else
    printf 'Installed cagents %s; the background service will start at graphical login.\n' "$VERSION"
fi
# A new shell may still lack the directory, so say what works in this one.
case :${PATH:-}: in
    *":$HOME/.local/bin:"*) open_command='cagents ui' ;;
    *) open_command="$HOME/.local/bin/cagents ui" ;;
esac
printf 'Open cagents from your application menu, or run: %s\n' "$open_command"
