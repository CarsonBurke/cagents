# Iced keyed child reconciliation patch

Source: `iced/core` from [pop-os/libcosmic](https://github.com/pop-os/libcosmic/tree/caec74c2559924443f12fc6faf97a5bcefe6271d/iced/core), revision `caec74c2559924443f12fc6faf97a5bcefe6271d`. The upstream MIT license is included. The manifest preserves the pinned dependency graph outside its upstream workspace.

`Tree::diff_children_custom` now assembles reconciled children in widget order. The pinned implementation diffs named children at their old indices and truncates before matching. Reordering a named button across an unnamed spacer leaves the spacer's childless tree under the button, which panics during layout. Reordering, inserting, and removing children must retain each surviving named tree at its new index. Unnamed children retain positional matching; repeated names are consumed in order instead of overwriting a prior tree. Custom names must still be unique within a native frame because the runtime named-state cache is keyed by name. Children whose names already stand in the new order are diffed in place, without building that index.

Regression coverage includes core tree state continuity and a native `UserInterface` rebuild of mixed named buttons and spacers in `crates/cagents-ui/src/interaction.rs`. Remove this patch when the pinned upstream core provides equivalent reconciliation.

Run the core regressions as a standalone package:

```sh
cargo test --manifest-path vendor/iced-core/Cargo.toml reconciliation_tests
```

Cargo cannot run these dev-dependency tests with `-p iced_core` from the parent workspace because this vendored package is not a workspace member. Its standalone lockfile and build artifacts are local test output.

## Explicit click timestamps

`mouse::Click::new_at` accepts an explicit timestamp so gesture fixtures can
exercise real event dispatch without depending on test execution speed.
`Click::new` still uses `Instant::now`; the existing consecutive-click policy
is unchanged, including the inclusive 300 ms deadline, position tolerance,
button matching, and single/double/triple progression.

Run the focused standalone timing regression with:

```sh
cargo test --manifest-path vendor/iced-core/Cargo.toml \
  mouse::click::tests::consecutive_clicks_include_the_deadline_and_reset_after_it
```

## Text live regions (#7517)

Text exposes its label as a paragraph. The upstream polite live setting
announced every new label and every change to its text, including counters
and relative times. Use `Text::live` for feedback that needs to reach the
reader while focus stays elsewhere, such as a composer submission error.
The iced contracts exercise both ordinary and live text through the AT-SPI
adapter.

## Custom ID hashing

Custom widget IDs now hash their names, matching their existing equality comparison. Regression tests cover rebuilt named IDs, unique IDs, and sets. This implementation is selected without accessibility; the corresponding accessibility ID implementation is patched in `vendor/iced-accessibility`.

## Drag destination registration order

`DndDestinationRectangles::into_rectangles` retains insertion order for internal
widget traversal. Scrollable and scale wrappers extract, transform, and append
these lists; reversing on each extraction made overlapping target priority
depend on the number of enclosing wrappers. The patched Winit consumer uses
`into_native_rectangles` to reverse once when registering the final native list.
App regressions cover plain, nested surface, real Scrollable, file-drop scaling,
and combined wrappers with a preceding root sibling.

## Text cursor blink schedule

`text::Blink` is the one schedule for every text cursor: an interval, and a
timeout after the last input when the cursor rests visible and needs no more
frames. Its default, 500 ms with a ten-second timeout, matches GTK's
`gtk-cursor-blink-timeout`. iced's `TextEditor` and `TextInput`
(`vendor/iced-widget`), libcosmic's `TextInput` (`vendor/libcosmic`), and the
app's code editor and terminal use it, so a focused field stops repainting its
window twice a second while nobody types.

`Blink::current()` is the schedule those cursors draw with: the desktop's, once
the app has read it and recorded it with `Blink::set_preferred`, otherwise the
default. A desktop that turns blinking off records `Blink::STEADY`, whose zero
timeout keeps the cursor visible and asks for no frames at all.

```sh
cargo test --manifest-path vendor/iced-core/Cargo.toml text::blink
```

## Focus stops

`Focusable::is_focus_stop`, true by default, lets a widget that cannot be
activated now, such as a disabled button, stay out of keyboard traversal while
still being reported to operations. `count`, `focus_next` and `focus_previous`
consider only stops, plus the focused widget, so traversal moves on from a
control disabled while it held focus. `focus` by id is unchanged. libcosmic's
button uses this (`vendor/libcosmic/PATCH.md`); the app regression is
`ui_controls::button::tests::disabled_buttons_are_not_focus_stops`.

Selectable `Text` is no stop: Tab stopped on every paragraph of a dialog or
card, which nothing on it answers. A click still focuses it, for Ctrl+A and
Ctrl+C, and Tab then moves on from there. `Text::focus_stop(true)` makes one a
stop where nothing else copies it. It is reported to operations with its ID, so
the window can tell assistive technology what has focus; it was reported
without one, which read as the window itself. `Focusable::is_control`, true by
default, is false for it, so a caller that acts on the focused control can pass
over text. The app regressions are
`a_questions_words_are_no_stop_and_are_named_once_clicked` and
`escape_over_text_selected_in_a_card_refuses_nothing` in
`crates/cagents-ui/src/app/chat_ui/request_keys.rs`. Remove when upstream keeps
selectable text out of traversal and names it.

## Relative span size

`Span::relative_size` scales a span's own `size`, or the paragraph's size
when it has none. Unlike `size`, it
keeps the paragraph's line height when the span sets none. Inline code in
chat prose uses it to sit a step smaller than the sentence around it without
changing the height of the lines it falls on (cagents#3002). `Span::metrics`
resolves a span's font size and line height in a paragraph. The renderer's
`Paragraph::with_spans` (`vendor/iced-graphics`) and the app's own shaping
for long paragraphs both take a span's metrics from it, so they agree.

`Span::inline_padding` lays out room in logical pixels at a span's start and
end, like CSS inline padding. Unlike the draw-only `padding`, it moves the
text around the span and lies inside its glyph bounds, so the highlight
covers it. Inline code uses it to keep its chip clear of the letters and
punctuation beside it. It maps to cosmic-text's `Attrs::inline_padding`
(`vendor/cosmic-text/LOCAL_CHANGES.md`).

`Span::inline_box` lays a span out as one atomic box, a width in EM of the
span's size, like a CSS inline replaced element (cagents#6610). The span's
text keeps its glyphs and source ranges for hit testing, selection and Find,
but never wraps inside and takes exactly that width, all of it in its first
glyph's bounds. Inline math in chat draws its typeset formula over the box
from `span_bounds` and keeps its LaTeX source as the span's invisible text.
It maps to cosmic-text's `Attrs::inline_box` and takes part in `Span`
equality, since it changes what is shaped.

```sh
cargo test --manifest-path vendor/iced-core/Cargo.toml text::span_metrics_tests
```

# Editor overscan (#2824)

`text::Editor` has three default methods, `set_overscan`, `overflow` and `caret`. They let the widget ask the renderer to lay out and draw lines into its padding, and report how far the text continues past each end of the text area, up to one line height, whether or not the overscan draws it (cagents #3044). `caret` returns the line the caret is on while nothing is selected and that line is drawn, so the app can keep that line out of the fade. The defaults do nothing and report zero, so editors without overscan behave as upstream. See vendor/cosmic-text/LOCAL_CHANGES.md.

## Animation frames that only present (#3581)

A widget whose drawing changes with time alone can ask for frames that
present the window's last drawing again instead of drawing its widgets:
`Shell::request_animation` with a `window::AnimationRequest` (every display
frame, or once per interval). Requests combine to the most frequent one,
through `Shell::merge` like redraw requests, and last until the window next
draws its widgets, so a widget renews its request on every
`RedrawRequested` it still animates on.

The renderer does the animating. `Svg::spin` takes a `svg::Spin`, a steady
turn from an instant with a period; `Spin::angle` gives the turn at a given
instant. The pinned wgpu renderer adds it to the SVG's rotation when it
draws a frame (see `vendor/iced-wgpu/README.cagents.md`). A renderer that
ignores it, such as the software fallback, draws the SVG at its `rotation`,
which the widget sets to the angle at its last redraw event, so between
the frames that draw the widgets such a spinner holds still.

The shell side is in `vendor/iced-runtime` (`UserInterface::is_drawn`) and
`vendor/iced-winit` (when a frame may only present). The app's activity
spinner (`crates/cagents-ui/src/ui_controls/gauge.rs`) is the user. Remove
this when the pinned dependency offers an equivalent way to animate without
drawing every widget.

Run its standalone tests with:

```sh
scripts/cargo-gate test --manifest-path vendor/iced-core/Cargo.toml -- svg::tests window::animation_request
```

## Selection span (#3693)

`text::Editor::selection_span` reports the span the selection covers, as a
`Cursor` whose `selection` is the end the reader is not moving. A word or line
selection's `cursor` reports only the points the reader clicked and dragged
to, which the selected text alone cannot always place: in `中中中`, the `中中`
selected around a click between the first two fits at either of two places.
The default returns `cursor`, which is exact for an editor whose selections
are plain ranges; iced_graphics overrides it with cosmic-text's selection
bounds (vendor/iced-graphics/README.cagents.md), and iced_widget's
`text_editor::Content::selection_span` exposes it. The app's composer and
code editor measure edits, keep `[Image N]` references whole and place late
insertions from it. `attachment_draft::tests::word_and_line_selections_report_and_edit_the_span_they_cover`
covers it.

## Inline boxes

`text::Editor::set_inline_boxes` takes `InlineTokens`, pairs of literal text
and a width in ems, and asks the editor to lay every occurrence of each text
out as one unbreakable box of that width; `inline_boxes` reports where each
drawn box is, by line, byte range and bounds. The defaults do nothing, so an
editor without inline layout keeps plain text. iced_graphics implements them
with cosmic-text's inline boxes (vendor/iced-graphics/README.cagents.md), and
iced_widget's `TextEditor::inline_boxes` and `text_editor::Content::inline_boxes`
expose them. The chat composer stands each `[Image N]` reference's chip in its
box. They are an editor extension rather than a highlighter `Format` field
because iced_highlighter, a git dependency, builds `Format` by struct literal.
`repository_widget::text_editor::tests::native_inline_boxes_take_their_width_whole_and_follow_edits`
in cagents-ui-kit covers them. Remove them when the pinned editor lays out
inline objects.

## Shared descendants for retained layouts

`layout::Node::share_children` lets retained transcript rows keep the
descendants of a cached layout in shared storage. A clone can be positioned
independently in its parent column without copying the layout below it.
Ordinary layout construction continues to store descendants in a vector.
The chat UI's retained-layout tests cover reuse and recomputation at a
different width.

## Held keys belong to the control they went down on

`keyboard::Held` remembers the key a control saw go down while it had focus,
until that key is released. `Held::admits` refuses a repeat of any other key:
a key pressed on one control that moved focus, as Enter on the image viewer's
Close hands the composer the keyboard, keeps repeating at the new focus, and a
held Enter there sent the draft (cagents #7283). A modifier pressed while a
key is held leaves that key repeating, as Shift does when it joins a held
arrow. The vendored text editor, and libcosmic's text input and button,
consult it before acting on a key, and take a refused repeat only when they
would have acted on it, so a held Tab still moves on through the window. A
release the control never sees, as under a keyboard-modal popup, can leave
its key admitted until the next press it does see. The
`keyboard::held` unit tests cover the rule, and
`enter_held_on_close_leaves_the_draft_unsent` in crates/cagents-ui covers the
viewer. Remove this when upstream widgets ignore repeats they did not see
pressed.

## Repeated custom IDs (#7005)

`Tree::take_all_named` keeps one entry per custom widget ID, so a second
widget with the same name used to replace the first one's state silently. The
widget left without state then panicked later, far from the cause, such as
cosmic's `Button::draw` reporting "Downcast on stateless state". Debug builds
now assert when extraction meets a name it has already taken, naming the ID,
wherever the two widgets sit in the tree. In a release build `Tree::diff` gives
the widget left without state its initial state and children again, so repeated
IDs lose what that widget remembered instead of ending the application. That
covers widgets of one type which are diffed: one of another type, or in a
subtree that skips `diff`, still needs its ID to be unique.
`extracting_named_state_reports_duplicates_across_branches` and
`a_widget_whose_state_another_took_starts_afresh` in
`tests/support/iced_tree.rs` cover both.

## Reduced motion and smooth wheel animation hooks (#3501)

`animation::reduced_motion` / `animation::set_reduced_motion` store the
desktop's reduced-motion preference process-wide (mirroring `text::Blink`).
`operation::Scrollable` adds default methods `target_offset`,
`is_wheel_animating`, and `anchor_to` so layout-time anchor corrections (such
as transcript history prepends or row settling) can shift both current and
in-flight wheel-animation targets without cancelling the user's wheel glide,
and wrappers can distinguish wheel-animation frames from programmatic jumps.

## Isolated named-state subtrees and scoped layout invalidation (#8080)

`Tree::new_isolated` sets `Tree::isolated_named` on a subtree root, causing
enclosing `Tree::take_all_named` and `Tree::restore_cached_named_states`
traversals to stop before that descendant so unchanged retained subtrees are
not walked on every frame while keeping their child `Tree` in `Tree::children`
(including when wrapped in transparent proxy widgets such as `Container` or
`Element::map`). Retained containers reconcile their isolated child via
`Tree::diff_isolated` (panic-safe scoped `NAMED` swap + restore) or
`Tree::diff_in_place_isolated` (empty `NAMED` scope for structurally stable
shells), both of which preserve `isolated_named` on the root.

`Shell::track_layout_invalidation` runs an update closure and reports whether it
invalidated layout without losing any earlier invalidation on the shell.
`widget::operation::invalidate_layout` and
`widget::operation::track_layout_invalidation` let widgets and `Operation`
implementations signal layout-affecting mutations during `operate()` to any
enclosing retained subtree or row without custom `Operation::custom` sentinels.
`isolated_subtree_primitives` in `crates/iced-contracts` covers these contracts.

## What invalidated a layout (#8946)

`Shell::invalidate_layout` records its caller (`#[track_caller]`), and
`Shell::layout_invalidation` returns the first one since the layout was last
valid. The shell only knew that some widget had asked for another layout of the
whole window, which said nothing about which. `iced_runtime` carries it in
`user_interface::State`, the shell names it in its warning about repeated
invalidation, and the application's UI trace counts relayouts by it. Remove this
when the pinned dependency reports the same.

## Selecting text over several lines

`Paragraph::hit_test` answers with a byte of the whole text; the pinned
renderer answered with a byte of the line hit, so pressing a later line of a
selectable `Text` selected on the first, and panicked where that byte fell
inside a character. `Text` also asks `Paragraph::highlight` for each selected
line instead of the first alone. Covered by
`plain_text_is_selected_on_the_line_that_was_pressed` in cagents-ui-kit.
Remove both when upstream selects across lines.

## Overlays that go by themselves

`Overlay::is_passing`, false by default, is true for one that shows only while
the pointer or the focus is where it is, such as the actions under a chat's
message. A group is passing when all of its overlays are. The workspace strip
keeps the widget state of a pane that another channel's strip takes the place
of, but not when something is open over the pane that nobody would close then.
`workspace_widget::shelf_tests` in cagents-ui-kit covers it.

## Window state change notification

`window::Event::StateChanged` notifies subscriptions when the window manager
changes a window's fill state (maximized or full screen) on a platform whose
toolkit does not report state changes directly, such as X11 `_NET_WM_STATE`
in `vendor/iced-winit`. Remove this when upstream emits window state changes
on X11.

## Logical word motions in `text::editor::Motion`

`Motion::PreviousWord` and `Motion::NextWord` move backward and forward by one
word in logical text order (mapping to `cosmic_text::Motion::PreviousWord` /
`NextWord`), unlike `WordLeft` / `WordRight` which mirror visually on RTL lines.
Word deletion chords use these so Ctrl+Backspace / Option+Backspace always delete
backward in logical text order.

`mouse::Interaction::Scroller` is new: the pointer is over the scroller of a
scrollbar, or drags it. `iced_winit`'s resize border leaves such a press to the
application; see its `README.cagents.md`. Remove it with that change.
