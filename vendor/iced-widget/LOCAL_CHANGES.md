Based on iced_widget 0.14.2 from pop-os/libcosmic revision
caec74c2559924443f12fc6faf97a5bcefe6271d, directory iced/widget. The source,
build script and upstream MIT license are kept. The manifest expands the
upstream workspace's dependency specifications and features unchanged, so the
dependency graph is the same; only the workspace lints are left out. Assets used
only by documentation are omitted. Root Cargo.toml selects this copy through the
existing libcosmic `[patch]`.

Build script adds the standard compile-time CAGENTS_CHECKOUT_ROOT identity anchor and runtime environment watch, paired with the build-hook entry in scripts/qualify-checkout-cache.py.

Local change: text cursors stop blinking (src/text_editor.rs, src/text_input.rs)

TextEditor and TextInput take their blink from `iced_core::text::Blink`, which
is vendored in vendor/iced-core. The cursor still alternates every 500 ms. Once
the field has gone ten seconds without input, the cursor rests visible and the
widget asks for no more frames. Any input that already restarted the blink
upstream restarts it here: typing, a binding, a click or regaining window focus.
TextEditor also restarts it on text committed by an input method, which upstream
left alone because its blink never stopped. Visibility and frame scheduling are
otherwise unchanged. The local CURSOR_BLINK_INTERVAL_MILLIS constants are
replaced by the shared schedule, read through `Blink::current()` so the app can
apply the desktop's blink interval and timeout, or hold the cursor steady when
the desktop turns blinking off.

Why: upstream, a focused field asks for a redraw every 500 ms for as long as it
keeps focus. Each redraw repaints the whole window. A chat composer holds focus
after a chat opens or a message is sent, so the app kept repainting while the
user read. On fw16 that was about 1% of a core, half the settled UI thread's
CPU, and five of its seven wakeups a second. The ten-second rest matches GTK's
gtk-cursor-blink-timeout default and VTE. The app's code editor
(src/editor_widget.rs), terminal (src/terminal/widget.rs) and libcosmic's
TextInput (vendor/libcosmic/PATCH.md) use the same schedule.

Coverage: vendor/iced-core's text::blink tests cover the schedule. The app's
terminal tests cover the rest and its restart, and docs/performance.md records
the native measurement ("Idle UI wakeups"). Remove this copy when the pinned
upstream widgets stop blinking on their own.

Local change: inline code styling (src/markdown.rs)

`Style::inline_code` styles a span as inline code. The app's own Markdown
renderer and this one share it, so chat prose and every `markdown::view`
surface draw inline code the same way. `Style` gains
`inline_code_relative_size`, the size of inline code relative to the text
around it, set through `Span::relative_size`, and
`inline_code_inline_padding`, room laid out before and after inline code
inside its background, set through `Span::inline_padding`. The defaults of
1.0 and 0.0 keep upstream's size and layout. `inline_code_color` becomes an `Option`, where `None`
leaves inline code in the color of the text around it. The default stays
upstream's white.

Why: monospace letters at the prose's size read larger and heavier than
the sentence around them, and full-strength ink made code brighter than the
prose (cagents#3002). The app's regressions are in
crates/cagents-ui/src/app/chat_ui/selectable_prose.rs and flow_layout.rs.

## Text editor overscan (cagents #2824)

`TextEditor::overscan(above, below)` lets text draw into the editor's top and bottom padding. The widget sets the overscan, limited to the padding, on its editor during layout, and clips the text, caret and selection to the text area plus that band, further limited to the inside of the editor's own border width, so drawn text never covers that border (cagents #3044). `overscan_bounds` computes that area: each extended edge moves inward onto a whole device pixel at the renderer style's scale factor. The renderer rounds clip rectangles to device pixels, so a fractional edge next to an antialiased border would otherwise take in a row of that border and paint over it. The placeholder still uses the text area. `Content::overflow` reports how far the text continues past each end of the text area, up to one line height, so the app can fade the band and the edge line when there is more, and `Content::caret` returns the line being edited, which that fade keeps clear of (`ui_controls::editable::editor`, `fade_into_padding`). `TextEditor::current_style` returns the style for the status the editor was last drawn in, so that fade can match the editor's own background.

Why: a scrolled composer draft was sliced at the padding's inner edge (#2824). Remove this when upstream editors can draw into their padding.

Dragging a selection into a band selects the line drawn there, and cursor reveal then scrolls it into view. The drag therefore scrolls one line for each pointer move inside the band, and stops while the pointer is still. iced still reports drags only within the widget's bounds.

## Scroller minimum length (cagents #3102)

A scrollable's scroller is proportional to the visible share of its content, but no shorter than 32 logical pixels (`MIN_SCROLLER_LENGTH` in src/scrollable.rs). On a track too short for that, it is at least half the track, so it always has room to travel: a drag is read back across that travel, and a scroller filling its track would divide by zero. Its position is the share of the scrollable content travelled, across the track left after the scroller, so it still reaches both ends. That is the mapping a drag already reads back through `Scrollbar::scroll_percentage_y`. Where the proportional length is above the minimum, the scroller is drawn where upstream drew it.

Why: upstream's minimum is 2 pixels. A transcript sized for its whole conversation, not just its loaded window, can be thousands of viewports tall, so its scroller shrank to a dot that was hard to see and to grab (cagents #3102). A track click centres the scroller on the pointer, so a click within half the scroller of either end lands on that end. Coverage: the `scrollable::tests` in this crate (`scripts/cargo-gate test --locked -p iced_widget --lib scrollable::`). Remove this when upstream's minimum is usable on very tall content.

## One scrollbar, and its parts for other widgets

`Scrollbar::default` is 4 wide with a margin of 2 rather than 10 wide against the edge, so a scrollable that names no direction gets the app's scrollbar. `Scrollbar::hidden` has no margin, as upstream's. `scroller_length` and `draw_scroller` are public: the app's code editor and terminal scroll their own content, and draw their thumbs with them.

Why: about 35 scrollables relied on the default and drew a bar twice as thick as the sidebar's. `the_default_scrollbar_is_the_apps` in `crates/cagents-ui-kit/src/design.rs` holds it to the app's measures. Remove this if upstream lets an application choose the default.

`Scrollable::mouse_interaction` reports `mouse::Interaction::Scroller` beside a scroller in its rail and while one is dragged, for `iced_winit`'s resize border; see `vendor/iced-winit/README.cagents.md`.

## Grid accessibility (cagents #3153)

`Grid` forwards its cells' accessibility nodes, in reading order, the way `Row` and `Column` do. Upstream's `Grid` has no `a11y_nodes`, so every control inside one was missing from the accessibility tree. The transcript's image gallery is a `Grid` of buttons, one per picture (crates/cagents-ui/src/app/chat_ui/images/tiles.rs); its tests read the tiles' names from that tree. Remove this when upstream's `Grid` forwards them.

## Mouse area exit without a cursor (cagents #3637)

`MouseArea` publishes `on_exit` when it was hovered and a pointer event arrives with no cursor position: the pointer left the window, a scrollable withholds the cursor because it is outside the scrollable's viewport, or a layer above makes it levitate. The area then counts as left, so moving back over it publishes `on_enter` again.

Why: this copy returned early whenever the cursor had no position, before its hover bookkeeping, so none of those cases ended the hover. The workspace tab strip is a scrollable whose tabs track hover through `on_enter`/`on_exit`; moving the pointer from a tab down into the pane left that tab drawn hovered, with its close button, beside the selected tab (cagents #3637). Upstream iced compares the cursor position on every event and so ends the hover. Coverage: `app::tests::tab_hover_ends_when_the_pointer_leaves_the_strip` in crates/cagents-ui. Remove this when the pinned upstream mouse area ends hover without a cursor.

## Accessibility through tooltips and wrapping rows (cagents #3259)

`Tooltip` and `row::Wrapping` report their content's accessibility nodes (`a11y_nodes`). Upstream they kept the trait's empty default, so a control under a tooltip, or in a row that wraps, was missing from the accessibility tree. Screen readers couldn't find it, and focus or click requests addressed to it never arrived. A tooltip reports its content and leaves the tooltip text out, as upstream does when it draws the tooltip. Wrapping reports what its row would.

Why: the composer's attachment tiles each sit under a tooltip in a wrapping row, and none of them reached assistive tools. The same applies to every other tooltip-wrapped control in the app. The regression test is `assistive_tools_find_every_tile_in_the_tray` in crates/cagents-ui/src/app/chat_ui/attachment_tile.rs. Remove this change when upstream forwards these nodes.

Local change: selection span (src/text_editor.rs)

`Content::selection_span` returns the editor's `selection_span`: the span a
word or line selection covers, which `Content::cursor` does not report. See
vendor/iced-core/README.cagents.md.

## A Markdown viewer draws its tasks (cagents #8824)

`markdown::Viewer` gains `task(settings, done)`, the mark beside a task list's
item, which the default viewer draws as before. The app's viewers draw its own
checkbox there (`ui_controls::Checkbox` in crates/cagents-ui-kit), so a task in
a pull request's description looks like every other checkbox. A numbered list
draws its tasks' marks too, after their numbers; upstream leaves them out, so
nothing says which are done. The regression is in
crates/cagents-ui-kit/src/code_fence.rs.

## A Markdown viewer sees its list items and table cells (cagents #7088)

`markdown::Viewer` gains `list_item(number, bullet, contents)` and
`table_cell(column, contents)`, which the default viewer returns as they are.
The app's viewers mark there which item or cell the text belongs to, so that
copying a selection keeps list markers and table rows
(`text_selection::markdown_blocks` in crates/cagents-ui-kit, whose
`text_selection/structure/tests.rs` holds the regressions).

Local change: image viewer zoom (src/image/viewer.rs)

`viewer::State` adds `scale()` and `zoomed(factor, min, max, fitted, bounds)`.
The chat image viewer reads the zoom to show it and zooms from buttons and keys
about the viewer's center, recentering each axis the image no longer overflows,
as a wheel turn does. Wheel and drag handling are unchanged.

## A text editor ignores repeats of keys pressed elsewhere (cagents #7283)

`TextEditor` captures and ignores a repeated key whose press it did not see
while focused (`keyboard::Held`, see vendor/iced-core/README.cagents.md). A
held Enter on a control that gave the composer focus used to send its draft
or break its lines. Its own held keys still repeat.

## Accessibility through stacks (cagents #7897)

`Stack` reports every layer's accessibility nodes (`a11y_nodes`), bottom layer
first, the way `Column` reports its children. Upstream it kept the trait's
empty default, so every control in a stack was missing from the accessibility
tree: screen readers couldn't find it, and focus or click requests addressed to
it never arrived.

Why: a control with a count pinned over it (`ui_controls::counted` in
crates/cagents-ui-kit) is a stack, and Automations, the former Worktrees button and a project's
pull-request button vanished from assistive tools whenever they showed a
count. The same applied to every other stacked view: the sidebar's member
avatars and rail, the repository pane's code and its overlay, the terminal and
document panes, and chat images. A stack that only repeats its control's name,
such as that count, a channel's member avatars and their count, a rail tile's
badges or the model rail's dot, is wrapped in `ui_controls::decorative`, which
publishes no nodes, so it is announced no differently than before.
Coverage: `sidebar::tests::automations_counts_automations_paused_until_the_user_acts`
in crates/cagents-ui-kit. Remove this when upstream's `Stack` forwards them.

## Accessibility through sensors

`Sensor` reports its content's accessibility nodes (`a11y_nodes`). Upstream it
kept the trait's empty default, so whatever a sensor measured was missing from
the accessibility tree.

Why: the window's tab strip sits in a sensor that reports its width, so no
screen reader could find a tab, its close button or the button that adds one.
The result message in the former Worktrees pane was silent for the same reason.
Coverage: `tab_strip::tests::a_strip_built_for_its_width_names_its_tabs` in
crates/cagents-ui-kit. Remove this when upstream's `Sensor` forwards them.

## Accessibility through keyed columns, pins, responsive content and rich text

`keyed::Column`, `Pin` and `Responsive` report their content's accessibility
nodes (`a11y_nodes`), and `Rich` reports its spans' text as one paragraph.
Upstream all four kept the trait's empty default. `Pin` also hands its content
the virtual offset it is given, as every other container does.

Why: the review of an automation and the notice about an unhealthy daemon are
keyed columns, so a screen reader found neither their words nor their buttons.
The text of the inspector's values, of highlighted setting names and of finished
plan steps was silent. `Rich` does not report its links as controls; nothing in
the app gives this one links. Rendered Markdown draws its own text, with links
that Tab stops at (`text_selection::links` in crates/cagents-ui-kit).
Coverage: `ui_controls::accessible_bounds::tests` in crates/cagents-ui-kit.
Remove this when upstream reports them.

## Accessibility through tables (cagents #3424)

`Table` reports its cells' accessibility nodes (`a11y_nodes`), as `Grid` does.
Upstream it kept the trait's empty default.

Why: Markdown's tables are drawn with it, so a screen reader found neither the
words nor the links of a table in a plan, a review comment or a previewed file.
Coverage: `text_selection::link_tests` in crates/cagents-ui-kit. Remove this
when upstream's `Table` forwards them.

## A scrollable's content may draw past its edges (cagents #8824)

`Scrollable::overhang` lets the content draw a little outside each side it
isn't scrolled past. A scrollable cuts its content off at its own bounds once
the content overflows, so a control that lies against a side, such as a
checkbox in a dialog too tall for its window, lost that line of its focus ring.
Without it, content is cut off as upstream does. The regression is in
crates/cagents-ui-kit/src/dialog_ui.rs.

## Markdown text read back and rebuilt (cagents #7498)

`markdown::Text::from_runs` builds a `Text` from `Run`s, stretches of text in
one style, and `Text::runs` reads one back as them. Upstream keeps a `Text`'s
spans private, so an `Item` can't be changed once `markdown::parse` made it.

Why: GitHub links `#12` and bare addresses that `parse` leaves as text.
crates/cagents-ui-kit/src/github_markdown adds those links to the `Item`s, and
reads a section's first sentence from them. Coverage:
`github_markdown::read::tests` in that crate.

`parse_with_raw_code` also reads no front matter, which GitHub has none of: it
would hide what a comment sets between two rules. `markdown::OPTIONS` names what
it does read, so the check for a text that nests too deep sees what it will.

Remove this when upstream lets a `Text` be built from its spans.

## Math in Markdown, drawn by the application (cagents #12237)

`parse_with_raw_code` and `parse_with_raw_code_and_ranges` take a `ReadMath`,
which makes the `Run` that shows each piece of math between dollar signs. The
parser reads math only when it is given one, so `parse` and `OPTIONS` are as
they were. A `Run` can now be `Drawn`: its text is laid out as one clear
`Span::inline_box` of a given width and line height, and the application draws
over it. `Text::drawn` lists those runs with their span's index. What is drawn
stays opaque here, so this crate knows nothing of TeX.

Why: upstream has no math at all, and a file's preview showed the TeX of every
formula. crates/cagents-ui-kit/src/code_fence/math.rs reads the formulas and
`text_selection::Rich` draws them. Coverage: `code_fence::math::tests` there.

Remove this when upstream lets an application read and draw math itself.

## Indented code in Markdown is a code block (cagents #12350)

`markdown::parse` and its variants read a code block written with four spaces
of indentation as a fence that names no language. Upstream starts a block only
at a fence but ends one for either, so indented code is an empty block whose
text runs into the next paragraph, or is lost. Coverage:
`code_fence::math::tests` in crates/cagents-ui-kit.

Remove this when upstream reads `CodeBlockKind::Indented`.

## Smooth mouse-wheel notch animation (cagents #3501)

`Scrollable` animates discrete mouse-wheel notches (`ScrollDelta::Lines`)
smoothly over 135 ms using a monotone cubic Hermite curve (pure cubic ease-out
from rest, velocity-preserving retargeting on consecutive notches in the same
direction, immediate reversal from the current offset when reversing, zero
overshoot, exact landing at the clamped target, and zero redraw requests once
settled). `ScrollDelta::Pixels`, scrollbar dragging, touch scrolling,
auto-scrolling, and programmatic `scroll_to` / `snap_to` apply immediately and
cancel any active wheel animation. Relative shifts (`scroll_by` and
`anchor_to`) shift both current offset and active animation origin/target so
transcript anchoring preserves smooth wheel scrolling across layout updates.
Notches at a top or bottom boundary neither animate nor capture the event,
preserving nested scrollable pass-through. When `iced_core::animation::reduced_motion()`
is active, `ScrollDelta::Lines` applies immediately with zero animation frames.
Coverage: `scrollable::tests` in this crate, `crates/cagents-ui-kit`, and
`crates/cagents-ui/src/app/chat_ui/scroll/tests.rs`. Remove this when the
pinned upstream `Scrollable` animates wheel notches natively.

## Primary selection in `TextEditor` (cagents #5886)

Text selected with the pointer becomes the desktop's primary selection once the
button is let go, and a middle click puts the caret there and pastes it, as in
other Linux text fields. libcosmic's `text_input` does the same.
Coverage: `ui_controls::editable::tests` in `crates/cagents-ui-kit`. Remove this
when upstream's `TextEditor` handles the primary selection.

## Command and an arrow up or down on macOS

`TextEditor` took Cmd+Left and Cmd+Right to the ends of the line but moved one
line for Cmd+Up and Cmd+Down, which go to the ends of the text in every other
Mac editor. Remove this when upstream maps them.

## A container with no content layout raises no overlay

`Container::overlay` returns `None` instead of panicking when its layout has no
child. The known cause of one is fixed in `vendor/iced-runtime/README.cagents.md`,
"An overlay is drawn with its own layout". Remove this with that change.

## Accessible bounds follow the scroll (cagents #9599)

Pictures, sliders, checkboxes, togglers and a scrollable itself take the virtual
offset off the bounds they report, as buttons already did, and a stack passes
its own on to its children. Without this a screen reader or magnifier is sent
to where they would be if nothing were scrolled. A scrollable also reports its
scroll bar when its content is taller or wider than it, and how far from the top
or left it is, from 0 to 100, wherever it is anchored; upstream compares the
content with itself and never does. `iced-core`'s text and libcosmic's flex row
do the same. Coverage:
`ui_controls::accessible_bounds::tests` in `crates/cagents-ui-kit`. Remove this
when the pinned dependency does it.

## A click after a right click in `TextEditor`

A right click records where libcosmic's wrapper opens its menu. Upstream the
next left click only cleared that and did nothing else. The message box and the
form editors use the widget without that menu, so their first click after a
right click was lost. The click now clears it and still places the caret.
Coverage: `ui_controls::editable::tests` in `crates/cagents-ui-kit`. Remove this
when upstream's click does both.

## Shift and a click in `TextEditor`

A press with Shift held moves the selection's end there, from the caret when
nothing is selected, and goes on as a drag, as in other text fields. Upstream it
dropped the selection. Coverage: `ui_controls::editable::tests` in
`crates/cagents-ui-kit`. Remove this when upstream's `TextEditor` extends it.

## A key press says whether it repeats and whether text is being composed

`text_editor::KeyPress` also has `repeat`, for a key still held down, and
`composing`, for an input method with text under way. A key binding can then
leave alone an Enter that was held or that ends a composition, as the message
box does before Enter sends what is queued. Coverage: `request_keys::tests` in
`crates/cagents-ui`. Remove this when upstream passes both.

## An `Svg` of a fixed size isn't measured

`Svg::layout` doesn't ask the renderer for the image's own size when both its
width and height are fixed. Upstream it always does, and the answer goes unused.
Measuring parses an image the renderer doesn't hold, and iced_wgpu lets go of
those it didn't draw, so the icons of controls that only show under the pointer
were parsed again at every layout. Coverage: `ui_controls::icon::tests` in
`crates/cagents-ui-kit`. Remove this when upstream skips it.

## Native word and line deletion in `TextEditor` and `TextInput` fixes

`text_editor::Binding` gains `DeleteWordBackward`, `DeleteWordForward`,
`DeleteLineBackward`, `DeleteLineForward`, and `Binding::is_edit()`.
`Binding::from_key_press` binds the platform's word/line deletion chords
(`Ctrl+Backspace`/`Ctrl+Delete` on Linux/Windows; `Option`/`Command` on macOS)
and requires exact modifiers for Enter, Backspace, Delete, Escape, and alternate
clipboard chords so every `TextEditor` gets consistent editing without custom
per-field wiring. `apply_binding` checks live `content.selection()` and uses
logical `Motion::PreviousWord`/`NextWord` so RTL lines and batched events behave
correctly.

`text_input` uses the event's live modifiers, only deletes on `Ctrl+X` when text
is selected, guards text insertion against control/command chords while
preserving multi-character compose/emoji text, and shares the same word-boundary
rule as `cosmic-text`.
