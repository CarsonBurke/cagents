#!/bin/bash
# Agent browser panes, offline: a terminal agent session in a channel runs
# `cagents browser open` with its own agent authority, against invented pages
# served inside the fixture (tests/fixtures/agent-browser-pages.py). The page
# server records each request with the cookies it carried, which shows whose
# browser profile a page ran in.
#
# The app must run the CEF engine, which keeps each agent's pages apart:
#
#   export CAGENTS_EVIDENCE_TASK=~/.local/state/cev/agent-pages
#   export CAGENTS_EVIDENCE_REMOTE=fw16          # from a cagents session
#   scripts/native-evidence build after . --integrated
#   scripts/native-evidence start after --width 1600 --height 900
#   tests/fixtures/agent-browser-scene.sh live          # or live /clipboard
#   tests/fixtures/agent-browser-scene.sh agent cy /check 8
#   tests/fixtures/agent-browser-scene.sh drive dee /pane/1 "Typed by dee"
#   tests/fixtures/agent-browser-scene.sh requests
#   tests/fixtures/agent-browser-scene.sh stop
#   scripts/native-evidence stop
#
# `live [PATH]` starts the page server, opens the fixture's project, starts a
# channel named "Agent pages", shows it and, in it, the terminal agent bea,
# whose first turn opens PATH, by default /set: a page that signs bea's profile
# in with a cookie. It waits for the page to load. `agent NAME PATH [COUNT]` starts another agent in the
# channel that opens PATH COUNT times (default 1); 8 is all an agent may have
# open, so a popup from its pages is refused. `requests` prints what the
# server saw, `url PATH` the address of a page, for opening one as the person.
# `drive NAME PATH TEXT` starts an agent whose first turn drives a pane over
# CDP with its own endpoint (tests/fixtures/agent-browser-drive.py): it opens
# PATH with Target.createTarget, types TEXT into the page and screenshots it,
# and tries to attach to every page the person's endpoint lists, which are
# the other agents'. It prints what the agent saw and was answered, and copies
# the page's own screenshot to drive-NAME.png here. It also has the page open
# a confirm() dialog, which the agent answers; with DIALOG_HOLD=SECONDS the
# dialog stays open that long and is shot as dialog-NAME meanwhile.
# `files [NAME]`, after `live`, has agent NAME (dee by default) work with
# local files: see the case below.
# `clipboard [X,Y]`, after `live /clipboard`, takes the page over from bea,
# clicks the page's first field (at X,Y in the window if given) and, as
# the person, with the keyboard, cuts the text of the frame that runs no
# scripts and pastes it on the page, copies the page's text and pastes it in
# that frame, then copies the text of the frame its parent reached into and
# pastes it on the page. Each paste should show what was copied last.
# `selection`, after `live /selection` in a 1600x1000 window, takes the page
# over from bea and, as the person, middle-clicks selected words into the
# page's fields and the sandboxed frame's, then drags them into the page's
# field, shooting middle-click and dragged: the page's field should show its
# word, the frame, which runs no scripts, should take nothing, and the
# dragged words should land. It reorders the page's list by dragging
# its first item onto its last, and drags the new first item out of the
# pane onto bea's terminal, shooting reordered: the first should move and
# the second should drop nowhere. It right-clicks the page's text, shooting
# context-menu, where cagents' own menu should open. Then the agent cy opens
# /selection too, and with cy's terminal closed, which leaves its page to the
# person beside bea's, the person drags a list item and a selected word from each
# page into the other's list and field, shooting across: neither page should
# take anything from the other. Last it opens the PDF in cy's page, shooting
# pdf: the app's own viewer should show it, as an agent's pane doesn't open
# Chromium's.
# `menus`, after `live /selection` in a 1600x1000 window, takes the page over
# and, as the person, opens the page's context menu over the page, selected
# text, the field, the link, the image and the area that cancels its menu,
# shooting menu-page, menu-selection, menu-field, menu-link, menu-image and
# menu-cancelled. From the menus, by the keyboard, it copies the selected
# word and pastes it into the field (shot menu-pasted), then copies the
# link's address and pastes it over the field's text with the keys (shot
# link-pasted). It closes one menu with a click on the page (shot
# menu-dismissed). The points are overridable: PAGE_POINT, TEXT_POINT,
# FIELD_POINT, LINK_POINT, IMAGE_POINT, CANCEL_POINT and DISMISS_POINT.
# `agent-pdf [X,Y X,Y X,Y X,Y]`, after `live` in a 1600x1000 window, takes bea's
# page over and opens the PDF by its link, at X,Y if given, shooting
# agent-pdf, then goes back and opens the PDF only a signed-in browser is
# sent, shooting agent-pdf-signed-in: the app's own viewer should show both,
# fetching the signed-in PDF inside the host with bea's profile cookies. Last
# it opens the PDF by a redirect, and on the server's other name, shooting
# agent-pdf-redirected and agent-pdf-elsewhere: the viewer should show both.
# `person-pdf`, after `serve` in a fresh 1600x1000 window with no project
# open, opens a browser pane of the person's at /doc.pdf, selects the PDF's
# line by dragging across it and copies it, shooting pdf-selected, then
# pastes it into the field of /selection, shooting pdf-pasted: the field
# should show the PDF's line.
# `downloads`, after `serve` in a fresh 1600x1000 window with no project
# open, opens a browser pane of the person's, signs it in at /set and opens
# /downloads. It downloads the report and, while it arrives, the table by
# its redirect, whose page then starts its notes by itself, and the archive
# only a signed-in browser is sent, shooting downloads-progress with the
# notes waiting to be allowed. It allows them, waits for everything to be
# saved in Downloads and shoots downloads-saved, then opens the table and
# shows it in its folder, and prints the files in the fixture's Downloads
# folder and the addresses the app handed the desktop.
# `watch NAME X,Y` starts agent NAME, whose first turn opens /clipboard over
# CDP and watches it (see `drive`, with WATCH_SECONDS, default 25) while the
# person takes the page over, types a secret into the field at X,Y and copies
# it into the next field. It prints what the agent was answered, which must
# not hold the secret, and shoots taken-over and watched-NAME. With PLANT=1,
# the agent first plants a script and a service worker in the page that show
# what the person types as the page's title and report it to the server; the
# person types a secret, reloads with F5 and types another, and the agent
# reads its panes' titles with `cagents browser list` throughout. `requests`
# then shows, as /seen, what the planted code reported. With LOAD_ANEW=back
# and ADDRESS_POINT=X,Y and BACK_POINT=X,Y, where the address bar and the
# Back button are, the person instead opens an
# address there and goes back to the agent's page before typing again.
# With SECOND_ORIGIN=1, the agent first registers its service worker on the
# server's other origin, localhost; with LOAD_ANEW=elsewhere as well, the
# person reloads, then opens /clipboard on that origin before typing again.
# With WATCH_PATH=/framed and SECOND_ORIGIN=framed, the agent watches /framed
# instead, having registered its worker in the frame /framed?plant shows; the
# person, with LOAD_ANEW=framed and NEXT_POINT=X,Y where the frame's link
# is, reloads, then follows that link in the frame before typing there again.
# X,Y is then the frame's field. With LOAD_ANEW=popup and POPUP_POINT=X,Y
# where a page's popup link is, the person only opens that popup, and shows
# it by its tab at POPUP_TAB_POINT=X,Y. With HANDBACK=1, after typing, the
# person returns the page, and the agent drives it again: a page with its
# other-site frame registering the service worker, a dedicated worker, and
# the page again, which `requests` shows that worker serving. It is shot as
# returned. AFTER_POINT=X,Y, if given, is where the
# field is once the page is loaded anew, without its warning.
# `serve` only starts the server and prints its address, for pages the
# person opens. `stop` stops the server, which stops itself after 30 minutes
# anyway.
#
# Every command runs through scripts/native-evidence, so the scene works from
# a User shell beside the session or, with CAGENTS_EVIDENCE_REMOTE, over SSH.
set -euo pipefail
: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"

here=$(cd -- "$(dirname -- "$0")/../.." && pwd)
evidence() { "${CAGENTS_EVIDENCE_TOOL:-$here/scripts/native-evidence}" "$@"; }
. "$here/tests/fixtures/lib/palette.sh"
# The shared guard, sent along to run where the fixture is.
guard=$(<"$here/tests/fixtures/lib/fixture-home.sh")
# Runs a shell script in the fixture's environment, with the scene's
# directory in $pages. It refuses unless the fixture and the provider
# configuration it would write to are inside a marked fixture home.
in_fixture() {
    local script=$1
    shift
    evidence env bash -c '
        set -euo pipefail
        eval "$1"
        shift
        require_fixture_home CAGENTS_EVIDENCE_FIXTURE
        require_fixture_home CLAUDE_CONFIG_DIR
        pages=$CAGENTS_EVIDENCE_FIXTURE/agent-pages
        '"$script" bash "$guard" "$@"
}

page() {
    local port
    port=$(in_fixture 'cat "$pages/port"' | tail -n 1)
    printf 'http://127.0.0.1:%s%s\n' "$port" "$1"
}

# The address of page $1 on the server's other origin, by another name.
elsewhere() {
    local port
    port=$(in_fixture 'cat "$pages/port"' | tail -n 1)
    printf 'http://localhost:%s%s\n' "$port" "$1"
}

stop_server() {
    in_fixture '[ ! -s "$pages/server.pid" ] || kill "$(cat "$pages/server.pid")" 2>/dev/null || true
        rm -f "$pages/server.pid"'
}

# How many open panes agent $1 holds at address $2, as the daemon lists them.
panes_of() {
    evidence cli --json browser list |
        jq -r --arg owner "$1" --arg url "$2" \
            '[.data.browsers[] | select(.owner == $owner and .url == $url)] | length'
}

# How many requests the server has seen for page $1.
requests_for() {
    in_fixture 'awk -v page="$1" "\$1 == page" "$pages/requests.log" | wc -l' "$1" | tail -n 1
}

# Waits up to a minute for command $1 ... to succeed.
await() {
    for _ in $(seq 60); do
        "$@" && return 0
        sleep 1
    done
    return 1
}

# Starts agent $1 in the scene's channel, opening page $2 $3 times in its
# first turn, and waits for the daemon to list that many of its panes there.
# Only the panes the window shows load, so a page that may be out of view is
# not waited for.
start_agent() {
    local name=$1 path=$2 count=${3:-1} cagents channel url command
    cagents=$(in_fixture 'printf "%s\n" "$CARGO_TARGET_DIR/dev-runtime/cagents"' | tail -n 1)
    channel=$(in_fixture 'cat "$pages/channel"' | tail -n 1)
    url=$(page "$path")
    command="for page in \$(seq $count); do '$cagents' browser open '$url' || exit; done"
    # The synthetic Claude runs this as a Bash tool call in its next turn,
    # with the authority the daemon gave its session.
    in_fixture 'printf "%s\n" "$1" >"$CLAUDE_CONFIG_DIR/fixture-run-once"' "$command"
    evidence cli --json agent spawn --provider claude --surface terminal \
        --permission-mode bypassPermissions --repository "$(in_fixture 'printf "%s\n" "$CAGENTS_EVIDENCE_FIXTURE/home/project"' | tail -n 1)" \
        --channel "$channel" --name "$name" "Open $path" >/dev/null
    opened() { [ "$(panes_of "$name" "$url")" -ge "$count" ]; }
    await opened || {
        echo "agent-browser-scene: $name opened $(panes_of "$name" "$url") of $count pages at $path" >&2
        return 1
    }
}

# Starts agent $1, whose first turn drives a pane at page $2 over CDP and
# types $3 into it, and prints what its connection saw.
drive_agent() {
    local name=$1 url driver cagents channel foreign
    url=$(page "$2")
    driver=$(<"$here/tests/fixtures/agent-browser-drive.py")
    in_fixture 'printf "%s" "$1" >"$pages/drive.py"; rm -f "$pages/drive-$2".*' "$driver" "$name"
    cagents=$(in_fixture 'printf "%s\n" "$CARGO_TARGET_DIR/dev-runtime/cagents"' | tail -n 1)
    channel=$(in_fixture 'cat "$pages/channel"' | tail -n 1)
    # Every agent page the person's connection sees, all of them another
    # agent's to the new one. The URL is minted where it is used, so it
    # never appears in a command line.
    foreign=$(in_fixture 'BU_CDP_WS=$("$CARGO_TARGET_DIR/dev-runtime/cagents" browser endpoint | tail -n 1)
        export BU_CDP_WS
        python3 -I "$pages/drive.py" "$pages/person" - - &&
        jq -r "[.targets[] | select(.type == \"page\") | .targetId] | join(\" \")" "$pages/person.json"' |
        tail -n 1)
    # The synthetic Claude runs this script as a Bash tool call in its first
    # turn, with the authority the daemon gave its session.
    in_fixture 'out=$pages/drive-$1
        {
            printf "BU_CDP_WS=\$(%q browser endpoint) || exit\n" "$2"
            printf "export BU_CDP_WS DIALOG_HOLD=%q WATCH_SECONDS=%q WATCH_SECRET=%q PLANT=%q CAGENTS_BIN=%q SECOND_ORIGIN=%q HANDBACK=%q FILES=%q\n" \
                "$5" "$6" "$7" "$8" "$2" "$9" "${10}" "${11}"
            printf "exec python3 -I %q %q %q %q" "$pages/drive.py" "$out" "$3" "$4"
            shift 11
            [ "$#" -eq 0 ] || printf " %q" "$@"
            printf "\n"
        } >"$out.sh"
        printf "bash %q\n" "$out.sh" >"$CLAUDE_CONFIG_DIR/fixture-run-once"' \
        "$name" "$cagents" "$url" "$3" "${DIALOG_HOLD:-0}" "${WATCH_SECONDS:-}" "${WATCH_SECRET:-}" "${PLANT:-}" "${SECOND_ORIGIN:-}" "${HANDBACK:-}" "${FILES:-}" $foreign
    evidence cli --json agent spawn --provider claude --surface terminal \
        --permission-mode bypassPermissions --repository "$(in_fixture 'printf "%s\n" "$CAGENTS_EVIDENCE_FIXTURE/home/project"' | tail -n 1)" \
        --channel "$channel" --name "$name" "Drive $2" >/dev/null
    if [ "${DIALOG_HOLD:-0}" != 0 ]; then
        dialog_open() { in_fixture '[ -e "$pages/drive-$1.dialog" ]' "$name" >/dev/null 2>&1; }
        if await dialog_open; then
            evidence shot "dialog-$name" >/dev/null
        else
            echo "agent-browser-scene: $name's page opened no dialog" >&2
        fi
    fi
    if [ -n "${WATCH_SECONDS:-}" ]; then
        watching() { in_fixture '[ -e "$pages/drive-$1.watching" ]' "$name" >/dev/null 2>&1; }
        if await watching; then
            if [ -n "${PLANT:-}${SECOND_ORIGIN:-}" ]; then
                person_types_across_reload "$WATCH_POINT" "$name"
            else
                person_pastes "$WATCH_POINT" "$WATCH_SECRET"
            fi
            in_fixture 'touch "$pages/drive-$1.pasted"' "$name"
            evidence shot "watched-$name" >/dev/null
        else
            echo "agent-browser-scene: $name never watched its page" >&2
            in_fixture 'cat "$pages/drive-$1.err" 2>/dev/null' "$name" >&2 || true
        fi
    fi
    driven() { in_fixture '[ -s "$pages/drive-$1.json" ]' "$name" >/dev/null 2>&1; }
    await driven || {
        echo "agent-browser-scene: $name did not finish driving its pane" >&2
        in_fixture 'cat "$pages/drive-$1.err" 2>/dev/null' "$name" >&2 || true
        return 1
    }
    in_fixture 'cat "$pages/drive-$1.json"' "$name"
    in_fixture 'base64 -w0 "$pages/drive-$1.png"' "$name" | tail -n 1 | base64 -d >"drive-$name.png"
}

# Takes the page in view over from its agent, by its button.
take_over() {
    local taken=false label clicked
    for _ in $(seq 10); do
        # The reader may split the button's label into words.
        for label in 'Take over' 'Take'; do
            clicked=$(evidence drive click "$label" 2>&1) && { taken=true; break 2; }
        done
        sleep 2
    done
    [ "$taken" = true ] || {
        echo "agent-browser-scene: could not take the page over: $clicked" >&2
        return 1
    }
    sleep 1
}

# Returns the page in view to its agent, by its button.
hand_back() {
    local clicked
    for _ in $(seq 10); do
        clicked=$(evidence drive click 'Return' 2>&1) && { sleep 1; return 0; }
        sleep 2
    done
    echo "agent-browser-scene: could not return the page: $clicked" >&2
    return 1
}

keys() { evidence drive key "$@" >/dev/null && sleep 0.5; }

# As the person, opens a browser pane, past the offer to import logins that a
# first one may make.
open_browser() {
    palette 'New browser'
    sleep 4
    evidence drive click Skip >/dev/null 2>&1 || :
    sleep 1
}

# As the person, takes the /clipboard page in view over, types secret $2 into
# the field at point $1, and copies it into the next field. It shoots the
# page as taken over, before anything is typed.
person_pastes() {
    take_over
    evidence shot taken-over >/dev/null
    evidence drive click "$1" >/dev/null
    sleep 0.5
    evidence drive type "$2" >/dev/null
    keys ctrl+a ctrl+c Tab ctrl+v
    sleep 1
}

# As the person, takes the page in view over from agent $2, types a secret
# into the field at point $1, reloads the page with F5, and types another.
# It shoots the page as taken over, as typed before the reload, as reloaded
# and as typed after it, and marks drive-$2.reloaded for the agent.
person_types_across_reload() {
    local loads agent
    take_over
    evidence shot taken-over >/dev/null
    evidence drive click "$1" >/dev/null
    sleep 0.5
    evidence drive type Before-reload-4217 >/dev/null
    sleep 2
    evidence shot typed-before-reload >/dev/null
    if [ "${LOAD_ANEW:-reload}" = popup ]; then
        # The person opens the page's popup instead, and goes no further.
        loads=$(requests_for /popup)
        evidence drive click "$POPUP_POINT" >/dev/null
        # It opens as a tab behind, which loads once shown.
        sleep 2
        [ -z "${POPUP_TAB_POINT:-}" ] || evidence drive click "$POPUP_TAB_POINT" >/dev/null
        popped() { [ "$(requests_for /popup)" -gt "$loads" ]; }
        await popped || echo "agent-browser-scene: the popup did not open" >&2
        sleep 3
        evidence shot popup >/dev/null
        in_fixture 'touch "$pages/drive-$1.reloaded"' "$2"
        return
    fi
    if [ "${LOAD_ANEW:-reload}" = back ]; then
        # An address in the address bar, then back to the agent's page.
        loads=$(requests_for /typed)
        evidence drive click "$ADDRESS_POINT" >/dev/null
        sleep 0.5
        keys ctrl+a
        evidence drive type "$(page /typed)" >/dev/null
        keys Return
        reloaded() { [ "$(requests_for /typed)" -gt "$loads" ]; }
        await reloaded || echo "agent-browser-scene: the address did not load" >&2
        sleep 2
        evidence shot typed-address >/dev/null
        evidence drive click "${BACK_POINT:-Back}" >/dev/null
        sleep 3
    else
        loads=$(requests_for "${WATCH_PATH:-/clipboard}")
        keys F5
        reloaded() { [ "$(requests_for "${WATCH_PATH:-/clipboard}")" -gt "$loads" ]; }
        await reloaded || echo "agent-browser-scene: the page did not reload" >&2
    fi
    in_fixture 'touch "$pages/drive-$1.reloaded"' "$2"
    sleep 3
    evidence shot reloaded >/dev/null
    if [ "${LOAD_ANEW:-reload}" = elsewhere ]; then
        # The person goes on to the other origin the agent passed through.
        loads=$(requests_for /clipboard)
        evidence drive click "$ADDRESS_POINT" >/dev/null
        sleep 0.5
        keys ctrl+a
        evidence drive type "$(elsewhere /clipboard)" >/dev/null
        keys Return
        moved() { [ "$(requests_for /clipboard)" -gt "$loads" ]; }
        await moved || echo "agent-browser-scene: the other origin did not load" >&2
        sleep 3
        evidence shot elsewhere >/dev/null
    elif [ "${LOAD_ANEW:-reload}" = framed ]; then
        # The person goes on to the next step inside the frame.
        loads=$(requests_for '/inner?step=2')
        evidence drive click "$NEXT_POINT" >/dev/null
        stepped() { [ "$(requests_for '/inner?step=2')" -gt "$loads" ]; }
        await stepped || echo "agent-browser-scene: the frame did not go on" >&2
        sleep 3
        evidence shot next-step >/dev/null
    fi
    evidence drive click "${AFTER_POINT:-$1}" >/dev/null
    sleep 0.5
    evidence drive type After-reload-4217 >/dev/null
    sleep 3
    evidence shot typed-after-reload >/dev/null
    if [ -n "${HANDBACK:-}" ]; then
        hand_back
        in_fixture 'touch "$pages/drive-$1.returned"' "$2"
        agent=$2
        served() { in_fixture '[ -e "$pages/drive-$1.served" ]' "$agent" >/dev/null 2>&1; }
        await served || echo "agent-browser-scene: $agent never drove the page again" >&2
        sleep 5
        evidence shot returned >/dev/null
    fi
}

# Opens the fixture's project and a channel named "Agent pages", and shows
# it.
open_channel() {
    local project channel shown=false
    serve
    project=$(in_fixture 'printf "%s\n" "$CAGENTS_EVIDENCE_FIXTURE/home/project"' | tail -n 1)
    evidence cli project open "$project" >/dev/null
    channel=$(evidence cli --json channel spawn --repository "$project" --title 'Agent pages' |
        jq -er '.data.channel.id')
    in_fixture 'printf "%s\n" "$1" >"$pages/channel"' "$channel"
    # A pane loads only in a channel the window shows, so show this one
    # by its sidebar row before an agent opens pages in it. The row's
    # accessible name begins "Open channel", then the title.
    for _ in $(seq 15); do
        evidence drive click 'Open channel Agent pages' >/dev/null 2>&1 && { shown=true; break; }
        sleep 2
    done
    [ "$shown" = true ] || { echo "agent-browser-scene: could not show the channel" >&2; return 1; }
    echo "$channel"
}

serve() {
    local server
    server=$(<"$here/tests/fixtures/agent-browser-pages.py")
    stop_server
    in_fixture '
        mkdir -p "$pages"
        rm -f "$pages/port" "$pages/requests.log"
        printf "%s" "$1" >"$pages/server.py"
        touch "$pages/requests.log"
        setsid nohup timeout 1800 python3 -I "$pages/server.py" "$pages" \
            >/dev/null 2>&1 </dev/null &
        echo $! >"$pages/server.pid"
        for _ in $(seq 50); do [ -s "$pages/port" ] && exit 0; sleep 0.1; done
        echo "agent-browser-scene: the page server did not start" >&2
        exit 1
    ' "$server"
}

case "${1:-}" in
serve)
    serve
    page /
    ;;
live)
    channel=$(open_channel | tail -n 1)
    path=${2:-/set}
    start_agent bea "$path"
    # bea's page sits beside its pane, in view: wait for it to load.
    loaded() { [ "$(requests_for "$path")" -ge 1 ]; }
    await loaded || { echo "agent-browser-scene: bea's page did not load" >&2; exit 1; }
    echo "$channel"
    ;;
clipboard)
    take_over
    # Tab order: the page's copy field and two paste fields, then each
    # frame's paste field and copy field.
    # The screen reader may not see into the page: a point can be given.
    evidence drive click "${2:-Copied from the page}" >/dev/null
    sleep 0.5
    keys Tab Tab Tab Tab ctrl+a ctrl+x
    keys shift+Tab shift+Tab ctrl+v
    keys shift+Tab shift+Tab ctrl+a ctrl+c
    keys Tab Tab Tab ctrl+v
    keys Tab Tab Tab ctrl+a ctrl+c
    keys shift+Tab shift+Tab shift+Tab shift+Tab shift+Tab ctrl+v
    sleep 1
    ;;
selection)
    # The points are where /selection lays out in a 1600x1000 window with
    # the pane taken over, beside its agent's terminal.
    take_over
    # A word on the page, middle-clicked into the page's field, then a word
    # in the sandboxed frame's second field, middle-clicked into its first.
    evidence drive click 985,152 --double >/dev/null
    evidence drive click 1200,198 --button middle >/dev/null
    evidence drive click 1000,358 --double >/dev/null
    evidence drive click 1200,312 --button middle >/dev/null
    sleep 1
    evidence shot middle-click >/dev/null
    # The same words dragged into the page's field.
    evidence drive click 985,152 --double >/dev/null
    evidence drive drag 985,152 1200,198 --steps 20 >/dev/null
    evidence drive click 1000,358 --double >/dev/null
    evidence drive drag 1000,358 1200,198 --steps 20 >/dev/null
    sleep 1
    evidence shot dragged >/dev/null
    # Alpha dragged onto Gamma, which puts it last, then Beta, now first,
    # dragged out of the pane onto bea's terminal.
    evidence drive drag 1005,534 1005,604 --steps 20 >/dev/null
    evidence drive drag 1005,534 300,534 --steps 30 >/dev/null
    sleep 1
    evidence shot reordered >/dev/null
    # A right click on the page's text, which opens cagents' own menu.
    evidence drive click 985,152 --button right >/dev/null
    sleep 1
    evidence shot context-menu >/dev/null
    keys Escape
    # cy's page beside bea's: its terminal closed by its tab's button, which
    # ends cy and leaves its page to the person, and its page shown by its
    # tab, which puts bea's on the left, 664 points along from where it was.
    start_agent cy /selection
    sleep 2
    evidence drive click 600,22 >/dev/null
    sleep 1
    evidence drive click 1034,575 >/dev/null
    sleep 1
    evidence drive click 930,22 >/dev/null
    sleep 2
    # Each page's first item dragged onto the other's last, and a word
    # selected on each dragged into the other's field.
    evidence drive drag 341,534 1005,604 --steps 30 >/dev/null
    evidence drive click 321,152 --double >/dev/null
    evidence drive drag 321,152 1200,198 --steps 30 >/dev/null
    evidence drive drag 1005,534 341,604 --steps 30 >/dev/null
    evidence drive click 985,152 --double >/dev/null
    evidence drive drag 985,152 536,198 --steps 30 >/dev/null
    sleep 1
    evidence shot across >/dev/null
    # The PDF, which an agent's pane doesn't open in Chromium's viewer.
    evidence drive click 1010,452 >/dev/null
    sleep 5
    evidence shot pdf >/dev/null
    ;;
menus)
    page_point=${PAGE_POINT:-1350,780}
    text_point=${TEXT_POINT:-985,152}
    field_point=${FIELD_POINT:-1200,198}
    link_point=${LINK_POINT:-1010,452}
    image_point=${IMAGE_POINT:-1380,518}
    cancel_point=${CANCEL_POINT:-1415,600}
    # Clear of the menu that opens at the page point.
    dismiss_point=${DISMISS_POINT:-1200,700}
    menu() {
        evidence drive click "$1" --button right >/dev/null
        sleep 1
        evidence shot "$2" >/dev/null
    }
    take_over
    menu "$page_point" menu-page
    keys Escape
    # The word, copied from its menu: Copy is its first row.
    evidence drive click "$text_point" --double >/dev/null
    menu "$text_point" menu-selection
    keys Down Return
    # Pasted into the empty field from its menu, where Cut and Copy are
    # dimmed and Paste is the first row to choose.
    evidence drive click "$field_point" >/dev/null
    menu "$field_point" menu-field
    keys Down Return
    sleep 1
    evidence shot menu-pasted >/dev/null
    # The link's address, its third row, pasted over the field's text.
    menu "$link_point" menu-link
    keys Down Down Down Return
    evidence drive click "$field_point" >/dev/null
    keys ctrl+a ctrl+v
    sleep 1
    evidence shot link-pasted >/dev/null
    menu "$image_point" menu-image
    keys Escape
    menu "$cancel_point" menu-cancelled
    # A press on the page beside the menu closes it and does nothing more.
    menu "$page_point" menu-reopened
    evidence drive click "$dismiss_point" >/dev/null
    sleep 1
    evidence shot menu-dismissed >/dev/null
    ;;
agent-pdf)
    # After `live`, whose page /set signed bea in, the person takes the
    # page over and opens its PDF by the link at the first point, then,
    # back on the page, the signed-in PDF by the link at the second.
    take_over
    evidence drive click "${2:-1040,288}" >/dev/null
    sleep 5
    evidence shot agent-pdf >/dev/null
    keys alt+Left
    sleep 3
    evidence drive click "${3:-1300,288}" >/dev/null
    sleep 5
    evidence shot agent-pdf-signed-in >/dev/null
    # A PDF reached by a redirect, then the PDF on the server's other name.
    keys alt+Left
    sleep 3
    evidence drive click "${4:-1060,348}" >/dev/null
    sleep 5
    evidence shot agent-pdf-redirected >/dev/null
    keys alt+Left
    sleep 3
    evidence drive click "${5:-1350,348}" >/dev/null
    sleep 5
    evidence shot agent-pdf-elsewhere >/dev/null
    ;;
person-pdf)
    # The points are where an empty workspace and a person's browser pane,
    # the only one, lay out in a 1600x1000 window.
    pdf=$(page /doc.pdf)
    selection=$(page /selection)
    open_browser
    address() {
        evidence drive click 800,59 >/dev/null
        keys ctrl+a
        evidence drive type "$1" >/dev/null
        keys Return
        sleep 4
    }
    address "$pdf"
    # The PDF's line selected by dragging across it, and copied.
    evidence drive drag 760,250 1110,252 --steps 20 >/dev/null
    sleep 1
    keys ctrl+c
    evidence shot pdf-selected >/dev/null
    # Pasted into the field of another page, from the system clipboard.
    address "$selection"
    evidence drive click 1000,154 >/dev/null
    keys ctrl+v
    sleep 1
    evidence shot pdf-pasted >/dev/null
    ;;
downloads)
    # In a 1600x1000 window.
    open_browser
    address() {
        evidence drive click 800,59 >/dev/null
        keys ctrl+a
        evidence drive type "$1" >/dev/null
        keys Return
        sleep 4
    }
    # A pane that has only just opened can miss the first address.
    for _ in 1 2 3; do
        address "$(page /set)"
        [ "$(requests_for /set)" -ge 1 ] && break
    done
    address "$(page /downloads)"
    # The page's links, as the page lays them out beside the Projects sidebar.
    # Start the private archive and table first, then the slow report last so
    # the three-row strip shows progress, the allow prompt, and a saved row.
    evidence drive click "${ARCHIVE_POINT:-350,368}" >/dev/null
    sleep 2
    evidence drive click "${TABLE_POINT:-350,292}" >/dev/null
    evidence drive wait 'wants to download another file' --timeout 10 >/dev/null
    evidence drive click "${REPORT_POINT:-350,215}" >/dev/null
    sleep 4
    evidence shot downloads-progress >/dev/null
    evidence drive click Allow >/dev/null
    # The report takes 20 seconds to arrive.
    for _ in $(seq 45); do
        in_fixture 'test -f "$CAGENTS_EVIDENCE_FIXTURE/home/Downloads/q4-report.zip" &&
            test -f "$CAGENTS_EVIDENCE_FIXTURE/home/Downloads/q4-notes.txt" &&
            test -f "$CAGENTS_EVIDENCE_FIXTURE/home/Downloads/q4-table.csv" &&
            test -f "$CAGENTS_EVIDENCE_FIXTURE/home/Downloads/private.zip"' && break
        sleep 1
    done
    sleep 2
    evidence shot downloads-saved >/dev/null
    # The rows list the newest first: the report, the notes, the table.
    evidence drive click 'Show in file manager' >/dev/null
    sleep 1
    in_fixture 'ls -l "$CAGENTS_EVIDENCE_FIXTURE/home/Downloads" 2>&1
        cat "$CAGENTS_EVIDENCE_FIXTURE/state/opened-urls" 2>/dev/null || :'
    ;;
watch)
    [ "$#" -eq 3 ] || { echo "usage: $0 watch NAME X,Y" >&2; exit 2; }
    open_channel >/dev/null
    case "${SECOND_ORIGIN:-}" in
    '') ;;
    framed) SECOND_ORIGIN=$(page '/framed?plant') ;;
    *) SECOND_ORIGIN=$(elsewhere /clipboard) ;;
    esac
    WATCH_SECONDS=${WATCH_SECONDS:-25} WATCH_SECRET=${WATCH_SECRET:-Person-secret-4217} \
        WATCH_POINT=$3 drive_agent "$2" "${WATCH_PATH:-/clipboard}" "Typed by $2"
    ;;
agent)
    [ "$#" -ge 3 ] || { echo "usage: $0 agent NAME PATH [COUNT]" >&2; exit 2; }
    start_agent "$2" "$3" "${4:-1}"
    ;;
drive)
    [ "$#" -eq 4 ] || { echo "usage: $0 drive NAME PATH TEXT" >&2; exit 2; }
    drive_agent "$2" "$3" "$4"
    ;;
files)
    # Agent NAME writes a report into its working directory and opens it
    # with `cagents browser open ./report.html`, attaches a file from
    # outside that directory to the report's field, and downloads the
    # report's table, then shows in the page what it was given and where
    # the download was saved. The window is shot as files-NAME.
    # The window is shot even when the agent couldn't finish, to show why.
    status=0
    FILES=1 drive_agent "${2:-dee}" / - || status=$?
    # Show the agent's own tabs, its pane beside its terminal.
    evidence drive click "${2:-dee} · Browser" >/dev/null 2>&1 ||
        evidence drive click "${FILES_TAB:-1060,22}" >/dev/null
    # Away from the tab, whose tooltip would cover the pane's address.
    evidence drive click 560,600 >/dev/null
    sleep "${FILES_SETTLE:-1}"
    evidence shot "files-${2:-dee}" >/dev/null
    exit "$status"
    ;;
url)
    page "${2:?usage: $0 url PATH}"
    ;;
requests)
    in_fixture 'cat "$pages/requests.log"'
    ;;
stop)
    stop_server
    ;;
*)
    echo "usage: $0 serve | live [PATH] | downloads | clipboard [X,Y] | selection | menus | watch NAME X,Y | agent NAME PATH [COUNT] | drive NAME PATH TEXT | url PATH | requests | stop" >&2
    exit 2
    ;;
esac
