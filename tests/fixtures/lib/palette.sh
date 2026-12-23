# The command palette, for scenes that go somewhere through it. Source it, with
# `evidence` defined as the scene's function that runs scripts/native-evidence.
#
#   palette TEXT   opens the palette, types TEXT and runs what it lists first:
#                  '# TITLE' opens a channel
#   work_board     opens Work and shows its board: Work opens on the view last
#                  chosen, at first on what comes next. Older revisions too.

palette() {
    local tries
    # A window that has only just started can miss the first press.
    for tries in 1 2 3; do
        evidence drive key ctrl+shift+p >/dev/null
        # The field's placeholder, palette_ui.rs's "Search everything: …". No
        # other control says it, and screen readers aren't given it, so it is
        # read from the screen.
        if evidence drive wait 'Search everything' --timeout 5 >/dev/null 2>&1; then
            # Joined, as a caller's `||` turns `set -e` off in here, and Return
            # on an empty field would run something else.
            evidence drive type "$1" >/dev/null && evidence drive key Return >/dev/null
            return
        fi
        # Close a palette that opened too late to be seen before trying again.
        evidence drive key Escape >/dev/null
        sleep 1
    done
    echo "${0##*/}: the command palette did not open after $tries presses" >&2
    return 1
}

work_board() {
    palette 'Open Work board' &&
        evidence drive wait 'Board' --timeout 10 >/dev/null &&
        evidence drive click 'Board' >/dev/null
}
