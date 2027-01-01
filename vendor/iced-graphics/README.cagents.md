# Rich paragraph ellipsis patch

Source: `iced/graphics` from [pop-os/libcosmic](https://github.com/pop-os/libcosmic/tree/caec74c2559924443f12fc6faf97a5bcefe6271d/iced/graphics), revision `caec74c2559924443f12fc6faf97a5bcefe6271d`. The upstream MIT license is included. The standalone manifest preserves the pinned dependency graph and feature defaults.

`Paragraph::with_spans` now applies the requested ellipsis strategy to the native text buffer, matching `Paragraph::with_text`. The pinned implementation stores the strategy but never applies it to rich paragraphs, so a highlighted one-line label clips instead of showing an ellipsis. This correction preserves source spans and avoids measuring/truncating labels on the application update thread.

`Paragraph::compare` counts another ellipsis strategy as another shape. The pinned one ignores it, so a rich paragraph given other room and another line limit at once keeps the old limit. `a_paragraph_is_shaped_again_for_another_line_limit` in `crates/iced-contracts` covers it.

The application regression compares native plain/rich paragraph bounds at narrow widths and after resizing. Native palette validation must also exercise highlighted long labels. Remove this patch when the pinned upstream renderer applies equivalent rich-text ellipsis.

# Lazy editor construction

`Editor::with_text` (`src/text/editor.rs`) no longer shapes the text it is given. The pinned constructor shapes every line, because the new buffer has no height yet, and it does so under the process-wide font write lock that every other text layout waits on. The first `update` usually discards that shaping anyway, because it gives the lines the widget's font; it also sizes the buffer, and then shapes only what its viewport shows. Restoring or recalling a 600 KB chat draft held the UI thread for about 300 ms in an optimized build (#2973); the file editor had worked around the same constructor since #675.

`editor_widget::tests::native_constructor_defers_shaping_to_the_viewport` checks that a long draft stays unshaped until the editor is laid out, and that laying it out shapes only its viewport. Remove this patch when the pinned upstream constructor stops shaping before it has bounds.

# Buffers that start empty

`Paragraph::with_text`, `Paragraph::with_spans` and `cache::Cache` make their buffer with `cosmic_text::Buffer::new_empty`. `Buffer::new` first shapes a line without text, which the text set next replaces. Remove this patch when the pinned upstream does the same.

# Relative span size

`text::to_span_attributes` converts a span to the cosmic-text attributes it
is shaped with. It takes the span's font size and line height from
`Span::metrics` (`vendor/iced-core/README.cagents.md`), so a span with a
relative size is shaped at that size on the paragraph's line height, and it
converts `Span::inline_padding` to EM at the span's size. `Span::inline_box`
is already in EM and passes through as cosmic-text's `Attrs::inline_box`.
`Paragraph::with_spans` and the app's own shaping for long paragraphs both use
it, so they agree. Spans without these are shaped as upstream shapes them.

# Editor overscan (#2824)

`Editor::set_overscan` forwards to cosmic-text's `Buffer::set_overscan`, and `Editor::overflow` reports how far the text continues above and below the text area, up to the buffer's line height. It counts what is scrolled out of view above and what is left below from the scroll position and line layouts, counting a line that is not laid out as one line height, so it does not depend on what the overscan draws (cagents #3044). `Editor::caret` is the caret on its drawn line, with the buffer's line height, and `None` while a range is selected or the caret's line is not drawn. Selection regions, the caret and the highlighter window cover the overscan bands too, so a selection or highlight continues into the padding. See vendor/cosmic-text/LOCAL_CHANGES.md; the app regression is `editor_widget::tests::native_overscan_draws_text_past_the_viewport_and_reports_how_far`.

# Drawn-text identity (#3564)

`paragraph::Weak::is_same_live` and `editor::Weak::is_same_live` tell whether two weak references refer to the same live paragraph or editor. A paragraph is reshaped with `Arc::make_mut` and an editor is edited by unwrapping and rewrapping its `Arc`, so either moves to a new allocation while a frame's weak reference is outstanding; the same reference therefore means the same contents. iced_wgpu uses this to reuse a frame's prepared text (vendor/iced-wgpu/README.cagents.md). `cache::Cache::keep` keeps an entry through the next trim without allocating it, so a group whose glyphs are reused keeps its shaped cached text. `drawn_identity` in `crates/iced-contracts` covers both.

# Layer stack revision (#3581)

`layer::Stack::revision` changes whenever the stack's layers may have: on a
reset, a pushed clip, or a borrow of the current layer to draw. Merging leaves
it alone: the renderer reads the revision first and merges only what it is
about to prepare, since merging merged layers can still move primitives
between layers with different clips. iced_wgpu presents
unchanged layers again without preparing them while it holds
(vendor/iced-wgpu/README.cagents.md). `layer_revision` in
`crates/iced-contracts` covers it.

# Presentation timing

`present` (`src/present.rs`) times one presentation by stage: acquiring the
surface image, preparing and rendering the layers, finishing and submitting
the command buffer and swapping, with the presenting thread's CPU time over
all of it and the number of layers drawn, or of their pieces. The
shell brackets each presentation with `begin` and `end` only while the
application traces frames (vendor/iced-winit/README.cagents.md), and the wgpu
compositor marks each stage with `lap` (vendor/iced-wgpu/README.cagents.md).
Until a shell enables it, each call touches one thread-local cell and reads no
clock.
It answers whether a cheap frame's presentation is CPU encoding or waiting on
the GPU or the compositor. `present_timing` in `crates/iced-contracts` covers
it. Remove it when the pinned dependency offers
equivalent timing.

# Selection span (#3693)

`Editor::selection_span` implements `text::Editor::selection_span`
(vendor/iced-core/README.cagents.md) from cosmic-text's `selection_bounds`,
which expand a word or line selection to the words or lines around its anchor
and caret. Its moving end is the caret's side: the end when the anchor is at
or before the caret, the start otherwise. An empty span is no selection.
Remove it when the pinned upstream editor reports a selection's bounds.

# Extending a word or line selection

A word or line selection covers more than the points it was made between, so
`Action::Select` moved a caret hidden inside it: after a double click, the first
Ctrl+Shift+Right only reached the word's end, and nothing changed on screen.
`Action::Select` now turns such a selection into a normal one over its bounds
first, and moves the caret's side of it, or the side ahead of the motion when
the selection was made at one point. Covered by
`a_double_clicked_word_extends_from_its_edge_in_the_file_editor` in
cagents-ui-kit and `a_double_clicked_word_extends_from_its_edge_in_the_composer`
in cagents-ui. Remove this patch when upstream moves the edge a selection shows.

# Inline boxes

`Editor::set_inline_boxes` implements `text::Editor::set_inline_boxes`
(vendor/iced-core/README.cagents.md). Before shaping, each line that will be
shaped gets an attribute span per token occurrence: transparent text with
cosmic-text's `inline_box` of the token's width, which shapes the token as one
atomic box without changing the line's height. A change of tokens or font
re-attributes every line; otherwise only unshaped lines around the viewport
are, so typing costs one line. `inline_boxes` reads each box's first glyph
from the drawn runs. Remove it with the core extension.

# Whole-text hits

`Paragraph::hit_test` adds the start of the line it hit
(vendor/iced-core/README.cagents.md).

# Highlighting lines that are not laid out

`Editor::highlight` expected a layout of every row that the editor's height
divided by the row height gives. Layout adds up row heights instead, and in
`f32` that can come to a row fewer at a fractional row height; the window
closed at such a height. It now stops at the first line without a layout, which
nothing draws, and forgets the cached caret afterwards, since its last layout
may scroll. Covered by `every_pane_height_draws_at_a_fractional_line_height`
in cagents-ui-kit.

# A lost graphics device

`SurfaceError::DeviceLost` tells the shell that the compositor, and every
surface and renderer it created, must be replaced. See
"A lost graphics device closes no window" in `vendor/iced-winit/README.cagents.md`.
`request_device_loss` causes one on purpose, for development builds.

# Installed fonts from the application

`text::load_installed_fonts_with` lets the application put the installed fonts
into the global font system. Upstream opens every one of them before the first
text is shaped, which can hold up the first frame for half a second. The
application keeps what they say (`installed_fonts` in cagents-ui-kit).
`an_application_loads_the_installed_fonts_itself` in `crates/iced-contracts`
covers it. Remove this patch when upstream takes a font database.

# A selection that holds nothing

`Editor::copy` is `None` for a word or line selection on an empty line, which
upstream reports as an empty string. The word and line deletions ask it whether
there is a selection to delete, and Copy and Cut whether to replace the
clipboard. Covered, with the matching change in
`vendor/cosmic-text/LOCAL_CHANGES.md`, by
`deletions_at_line_edges_also_work_after_a_click_that_selects_nothing` in
cagents-ui-kit.
