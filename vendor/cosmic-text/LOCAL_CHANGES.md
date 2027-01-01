Based on crates.io cosmic-text 0.19.0, checksum
be17b688510d934ce13f48a2beba700e11583e281e0fda99c22bb256a14eda73.
Source, upstream test targets, font fixtures and licenses are retained. Local
changes combine the additive snapshot API below, wrapped ellipsis corrections,
a checkout identity anchor and font matching without reading font files.
Screenshot documentation is omitted.

Local API: immutable full-context LayoutSnapshot and visual projections.
This is not an incremental shaper. Creating a snapshot requires existing complete
layout and consumes Buffer, moving its layout vectors while releasing duplicate
ShapeLine caches. It rejects unshaped lines without shaping them. project copies
only selected visual-line glyphs into a display Buffer, preserving glyph IDs,
fonts, metadata, decorations, Bidi levels, x/y positions and original source-byte
mapping. Generated cluster ranges are checked before UTF-8 slicing. There is no
unsafe code or public arbitrary layout-cache injection. Projection buffers are
read-only display products; edits/resizes require rebuilding from the source.

Why an additive dependency API is required: BufferLine owns private shape/layout
caches, Paragraph.buffer is immutable, and shape_until_scroll culls physical
paragraphs rather than wrapped visual lines. Raw Weak<Buffer> alone still walks
all preceding wrapped visual lines. Arbitrary source chunks alter soft wraps,
ligatures, Arabic joining and paragraph Bidi context. This API keeps source
shaping intact and provides a bounded display projection without pretending that
initial shaping or the full snapshot's glyph memory are viewport bounded.

Changes to this API require crate tests, isolated browserless and integrated UI
checks, and application Paragraph geometry fixtures. Native selection, links and
Find must retain their source semantics. Measure CPU, input latency and process
RSS/PSS during opening, streaming, scrolling and hide/reveal; bounded display
projection alone does not establish those results. See docs/performance.md in
the application repository for the workloads and residency budgets. Upstream
adoption and application integration require separate review.

Wrapped ellipsis and checkout identity (cagents1473 / PR1483)

The union also backports the final wrapped-ellipsis separator correction from
peer ecfe42e7c30d9c26dd780cbe9fd2f2dde4570f19, based on cosmic-text PR535
head0c5d9c507798bcb779e5fbdb48ae339face06f9c, plus the peer's local
overwide-blank boundary extension. Only src/shape.rs changes glyph continuation;
no source text is trimmed. Library src/lib.rs adds the standard compile-time
CAGENTS_CHECKOUT_ROOT identity anchor, paired with the source-hook entry in
scripts/qualify-checkout-cache.py. Snapshot constructors, full-context ownership,
projections and original source-byte mappings remain unchanged from PR1316.

Incongruent spans traverse words backward and use an exclusive end index. When glyph wrapping starts the last row inside a word, its remaining glyphs are included in width admission. An empty fit ends at that partial-word boundary rather than the full word end, so a row with room only for the ellipsis cannot create an inverted glyph slice (cagents 357e4af2b).

All eight upstream integration-test targets, both benchmarks, development
dependencies, test profile, fonts and rendering fixtures remain available. The
wrapped_ellipsis target adds the peer's three bundled-font regressions; the UI
reexport regression checks the application's selected dependency. This union
adds no new library dependency or another root Cargo patch; the existing local
cosmic-text selection and UI unicase requirement remain unchanged.

The shape correction is confined to wrapped line/height-limited ellipsis.
Multiline End, Start and Middle share continuation handling; the new focused
End controls do not independently qualify every Start/Middle/Bidi geometry.
The retained upstream oracles and final composed UI/native/cache qualification
remain required. Prior separate PR1316/1473 execution is historical evidence,
not a claim that this source union has been built or run. See PROVENANCE.md.

Font matching without reading font files

Upstream FontMatchKey::new opens every face whose weight differs from the
requested one to read its wght axis, so the first match of each family, weight,
style and stretch in a FontSystem reads every installed font file: 1588 faces
on the build host, 73 to 117 ms each time, on the thread that shapes. FontSystem now asks a face for its weight axis only when fallback
considers that face, and remembers the answer per face until the database
changes. Matching and fallback choose the same faces as before: a face of the
requested weight, or a variable face whose wght range covers it, in the same
order. A face whose file cannot be read counts as not variable until the
database changes, where upstream would read it again at the next new match.
src/font/system/weight_match_tests.rs checks that matching reads no font file,
and src/font/system/fallback_choice_tests.rs that every fallback choice over
the repository fonts, for each family, weight, style and script, is the one
upstream made.

Installed fonts from the caller

FontSystem::new_with_installed_fonts is new_with_fonts for a caller that puts
the installed fonts into the database itself, because it knows what they say
without opening them all (crates/cagents-ui-kit/src/installed_fonts.rs).

Line strut

Every visual line reserves at least the ascent and descent of its line's
default font, like CSS's strut. Upstream centres each line in its line height
on the tallest glyphs it holds. A line holding only smaller or fallback
glyphs was therefore centred on those, and its baseline moved off the pitch
of the lines around it. The visible case was a wrapped line of nothing but
inline code, set a step below the prose but on the prose's line height. That
line sat half a pixel higher than its neighbours (cagents#3002).
ShapeLine::build looks up the default attrs' first font, which shaping
would choose for them, once per line through the cached font matches.
Layout raises each visual line's maximum ascent and descent to that font's at
the line's font size. A line that contains the default font's glyphs is
unchanged, because they already reach those maxima. The strut is skipped on
a line whose own spans set a line height shorter than the default font's
glyphs. Such a line is sized by its spans rather than by the default, as when
every span of a rich text sets a smaller size, and a strut would push its
glyphs out of the box, so it still centres on its own glyphs. A line sized
by the buffer's metrics is set in the default font and takes the strut.
tests/richtext_layout.rs
a_line_of_only_smaller_text_keeps_the_paragraph_baseline fails without the
strut, and a_line_sized_shorter_than_the_default_font_keeps_its_own_centre
covers the skipped case.

Lines that hold only fallback glyphs move onto the default font's baseline
too. That also applies outside chat, for example a terminal or editor row of
only emoji or CJK, which now lines up with rows that hold the default font.

Inline padding

Attrs::inline_padding reserves room in EM at a span's logical start and end,
like CSS inline padding. ShapeLine::build widens the span's first and last
glyph advances by it and shifts the visually leftmost one's x_offset, so the
room is laid out, wraps with the edge glyphs and lies inside their boxes,
where highlight bounds computed from glyph boxes cover it. cagents uses it for
the room around inline code inside its chip (cagents#3002). Shaping runs
break at a padded span's edges even when its font matches its neighbours', so
no ligature or cluster crosses them and the edges are always glyph
boundaries. One pass over a line's glyphs looks each glyph's edges up among
the sorted padded ranges. A padded span that crosses a hard line break is
padded at both ends of each line, like CSS's `box-decoration-break: clone`.
Room on a space that hangs at a wrap is not laid out, as that space is not.
tests/richtext_layout.rs inline_padding_lays_out_room_at_both_edges_of_a_span,
inline_padding_survives_a_same_font_ligature_edge and
inline_padding_of_ltr_code_in_an_rtl_paragraph cover it. Monospace width matching rounds advances to the cell width, so the
room is not meant for monospace-matched editors.

Breaks in inline code

Under Wrap::WordOrGlyph a word wider than the line is broken at the last glyph
that fits, which cut a name such as receipts_account_created_idx two letters
from its end. In a span with inline padding, which cagents gives to inline code
alone, such a word is broken after the last separator that fits (`_`, `/`, `.`,
`-` or `::`), and at the last glyph only where no separator does.
ShapeLine::mark_code_breaks marks ShapeGlyph::break_after once per shaped line;
layout_to_buffer goes back to the last mark. Words that fit a line, other spans,
other wrap modes and spans against their paragraph's direction wrap as upstream.
tests/richtext_layout.rs a_long_name_in_code_breaks_after_its_separators
covers it.

Inline box (cagents#6610)

Attrs::inline_box lays a span out as one atomic box of a width in EM, like a
CSS inline replaced element. cagents uses it for inline LaTeX math in chat:
the span holds the formula's source, which stays selectable, copyable and
findable, and the application draws the typeset formula over the box. The
span forms one non-blank word: break opportunities inside it are skipped and
its whitespace neither hangs nor counts as a blank, so the box wraps as a
unit and never inside. ShapeWord::atomic marks the box's word, which glyph
wrapping (Wrap::Glyph, and WordOrGlyph for a word wider than the line) never
splits: an overwide box takes a line of its own and overflows it. Shaping runs break at
its edges, as for inline padding. ShapeLine::build then gives the glyph at the
box's logical start the whole width and every other glyph in it none, before
inline padding is added, so the room lies inside that glyph's box and glyph
bounds cover exactly the box. Glyphs keep their source ranges and metadata,
so a hit in the box's left half lands before it and one in its right half
after its first character. The box does not change vertical metrics; callers
set the span's line height. Lines with box attrs skip word reuse, as any line
with spans does, and the defaults' box disables it too. A box crossing a bidi
level run is shaped in each run separately and so can break at that edge.
tests/richtext_layout.rs inline_box_lays_out_exactly_its_width_in_its_first_glyph,
inline_box_wraps_as_a_unit_and_never_inside, inline_box_hits_map_into_its_source
and inline_box_keeps_its_room_in_a_right_to_left_paragraph cover it; the
workspace package cagents-cosmic-text-contracts runs richtext_layout
(`mise run test:contracts`).

All upstream targets and reference images still pass.

Linear multiline insertion and deletion (cagents #3001)

Upstream Editor::insert_at inserts each new line at the same index of
Buffer::lines, which moves every line inserted before it, and delete_range
removes lines one at a time while collecting them at the front of the change.
Both are quadratic in the number of lines. Pasting 600 KiB of 80-byte lines
into the chat composer took about 170 ms, and deleting a selection that size
about 150 ms, while iced held the font system lock. insert_at now builds the
new lines and splices them in once, and delete_range drains the removed lines
once. Lines, endings, attribute splits, the returned cursor and the recorded
change are the same as upstream's. The application test
repository_widget::text_editor::tests::native_multiline_insert_and_delete_keep_lines_order_and_history
checks them, including undoing both changes.

Overscan for edge fades (cagents #2824)

`Buffer::set_overscan(above, below)` adds bands above and below the viewport. The lines in those bands are shaped and laid out, and `Buffer::draw_runs` yields them along with the visible runs, with negative `line_top` above the viewport and values past the height below it. `hit` uses `draw_runs`, so a click in a band lands on the line drawn there. `layout_runs`, scrolling, cursor reveal, PageUp/Down and the measured content height still use only the viewport, so the overscan never changes where the editor scrolls or how large it measures. The default overscan is zero, which keeps upstream behavior.

Why: an editor inside padding cut its text at the padding's inner edge, so a scrolled draft looked sliced in half (#2824). Drawing the neighboring lines into the padding lets the app fade them out instead.

Coverage: `editor_widget::tests::native_overscan_draws_text_past_the_viewport_and_reports_how_far` in cagents-ui. Remove this patch when upstream can draw text past the scroll viewport.

Plain ASCII shaping (cagents #5200)

Printable ASCII and horizontal tabs resolve to one left-to-right run. Build
that run directly and use the same font shaping and wrapping as other text.
ASCII runs also skip the Unicode script lookup for font fallback. A line
without attribute spans shares its default attributes across glyphs. The
wrapped_ellipsis contract checks the long-line span allocation and the final
glyph's source range.

Uniform same-line editor edits keep the unchanged byte ranges of the previous
shape. For long printable ASCII paragraphs without tabs or inline padding, a
whole word can keep its glyphs when line breaking finds the same range again
under the same font database. Moved words have their source offsets rebased.
The wrapped editor contract compares edited layout and caret positions against
a fresh layout, including a Unicode edit and a change in wrap width.

Unindent with the caret inside the indentation (cagents #1078)

`Action::Unindent` moved the caret and the selection anchor back by the width
of the whitespace it removed whenever they were past the line's last indent
stop. A caret inside the removed whitespace underflowed: a panic in debug
builds and a caret far past the line in release builds. Both now land on the
indent stop the whitespace was removed back to. The editor fuzz test
`editor_widget::tests` in cagents-ui-kit performs Unindent at random carets and
selections. Remove this patch when upstream clamps the adjustment.

Floor a glyph's vertical position (cagents #7918)

`LayoutGlyph::physical` snaps a glyph's vertical position to a whole pixel by
truncating it toward zero, so positions in (-1, 1) all land on row 0. A text
area whose origin is above the window's top, such as a long paragraph or a
code block scrolled partly out of view, drew its lines one pixel below where
the same origin one pixel lower would put them, and its text jumped a pixel
against everything around it as the origin crossed the top edge. It now
floors, which matches truncation for every non-negative position, so glyph
cache keys and the placement of text below the origin are unchanged.

Coverage: the `physical_glyph` contract in `cagents-cosmic-text-contracts`.
Remove this patch when upstream floors the position.

Projections keep their lines' paragraph positions (cagents #7919)

A projection's runs started at zero, and the application drew it at the
paragraph's position plus the first projected row's top. Renderers place a
glyph at `round(line_y * scale)` plus the floored text-area top, so moving
that top out of `line_y` rounded each line differently for every first row:
at scale 2 and a 19.6 px line pitch, every line of a long paragraph moved by a
device pixel whenever a row scrolled past the top. `Buffer` now has an
`origin`, zero except in a projection, where it is the first projected row's
top; `LayoutRunIter` accumulates line tops from it in the snapshot's order, so
projected `line_top` and `line_y` equal the snapshot's bit for bit and
`Buffer::hit` takes paragraph coordinates. The buffer's height and overscan
still measure from its first line. `LayoutProjection::top` is unchanged.
Covered by `tests/projection_line_origin.rs` (run through
`cagents-cosmic-text-contracts`, `mise run test:contracts`) and,
in cagents-ui, `projected_lines_land_on_the_same_device_pixels_at_any_first_row`.

Rich text records the separator that ended each paragraph

`Buffer::set_rich_text` splits at every Unicode paragraph separator but
recorded each as `LineEnding::Lf`. U+0085 and U+2029 are two and three bytes,
so an offset summed from the lines and their endings, as `LayoutSnapshot` and
the application's text selection sum it, fell short of the text after one and
could land inside a character, where slicing panics. `LineEnding` now has
`NextLine` and `ParagraphSeparator`. Remove this patch when upstream records
the separator.

A line's paragraphs may run opposite ways

`Buffer::set_text` splits only at CR and LF, so a line of plain text can hold
several bidi paragraphs, and shaping asserted that all run the same way. A
line whose paragraphs differ is now shaped in the direction of its first.
Remove this patch when upstream drops the assertion.

An edit marks the buffer for layout

`Editor` changed lines without setting a dirty flag, and a line that was never
laid out counts as clean. An edit that brought such a line into view while the
line it changed had been laid out again, as Backspace at the start of a line
and then Up does, left the viewport short of layouts, which iced's highlighter
relies on. Edits now set the flag that scrolling sets. Remove this patch when
upstream lays out the viewport after an edit.

The first two are covered by the `richtext_layout` contract, the last by
`an_edit_followed_by_a_move_lays_out_what_it_brought_into_view` in
cagents-ui-kit.

A word selection made at a word's edge takes that word alone

`Selection::Word` looked for a word start before its first index and a word end
after its last, never at them. A double click on the outer half of a word's
first or last letter puts the caret on that edge, so it took the neighbouring
word too. An index where one word starts, or one ends, now stays as that side's
bound. Where two words meet with nothing between, as Chinese characters do, the
selection still takes both. Covered by `a_double_click_takes_only_the_word_under_it`
in cagents-ui-kit, for each of its two editors. Remove this patch when upstream
keeps to the word.

The two bounds are the public `word_selection_start` and `word_selection_end`,
so that libcosmic's single-line `text_input`, which has no `Buffer` editor,
selects the same word (see vendor/libcosmic/PATCH.md).

A caret that reaches the word's edge therefore no longer takes the next word, so
extending the selection has to start from that edge: `Action::Select` in
vendor/iced-graphics does (see its README.cagents.md). Keep the two together.

A panic over some text or a glyph stays with that text or glyph

Text is shaped, laid out and rasterized on the thread that draws, and comes from
files and messages nobody has checked, so a panic in harfrust, skrifa, swash or
this crate closed the application, or failed every draw after it.
`FontSystem::contain` catches one and renews the scratch state it interrupted.
`BufferLine` then shapes that text with `Shaping::Basic`, and leaves the line
blank if that panics as well; `SwashCache` leaves the glyph out. The font
system remembers what panicked, so the next frame does not repeat it. A panic
hook can ask `is_containing_panics`. Without the `std` feature nothing is caught.

`BidiParagraphs::new` runs outside `FontSystem::contain`, so it no longer calls
`BidiInfo::new`. It needs only where paragraphs end, which is after each
character of class B. `tests/bidi_paragraphs.rs` compares it with `BidiInfo`.

Fallback glyphs are merged in one pass

`shape_run` searched and spliced the glyphs of a word once per character for
each fallback font, so a long word no installed font has stalled for minutes.
`take_fallback_glyphs` walks both lists once, with the same result. Both changes
are covered by `tests/contained_panics.rs` (`mise run test:contracts`). Remove
each when upstream does the same.

Spare visual lines are bounded

Layout reuses the visual lines the last layout left behind. All that any line ever
needed were kept, and each later line cleared all of them again: after a line of
1 MB, other text laid out with the same `FontSystem` took 22 to 39% more
instructions. At most 64 are kept now. `tests/richtext_layout.rs`
a_very_long_line_leaves_the_next_as_it_would_be checks that the next line comes out
the same. Remove this patch when upstream bounds them.

A run is shaped once and its glyphs are kept

Shaping was most of the time it took to set text, and words recur: in one
message, in the next, and all of them when a chat is shown again. A run is shaped
from its own text alone, so `ShapedRuns` keeps the glyphs of every run of up to
64 bytes, and `Shaping::run` gives each copy what its line adds: offsets, letter
spacing, color, metadata, flags and metrics. A run is found by its text, the font
its attributes ask for, their font features, the kind of shaping and the
direction. It goes once 16,384 to 32,768 other glyphs have been added since it was
last asked for, so the glyphs take at most 3 MB. `FontSystem::db_mut` forgets all
runs, as another font may then serve them. This takes the place of upstream's
`shape-run-cache` feature, which is off by default, keeps colors and metadata
with the glyphs, and forgets nothing unless the application has it do so.

What else a line cost then stood out:

- `AttrsList` holds its spans in a sorted `Vec` instead of a `RangeMap`.
  `span_at` also says how far a span reaches, so text in one span looks it up
  once and not for each glyph. This dropped the `rangemap` dependency.
- To see whether one style covers a word, every span of the line was compared with
  it. A line of 60 KB in which each word has a color took 13.8 billion
  instructions. It takes 72 million now that only the word's own spans are.
- A line that isn't ASCII went through all of `unicode_bidi`. Without a character
  that can change the direction it is one run from left to right, which
  `may_change_direction` finds out first.
- The probe for a ligature at a break between two marks asks for a kept run
  instead of finding a font and shaping each time.
- 32 shape plans are kept instead of 6. A font needs one for each script and set
  of features, and a message with bold, italic and code in it uses more than 6.

Glyphs and layout are the same as before, but for two cases. An ASCII word that
starts in a span and ends without one was set in the first part's font
throughout, such as the comma in `**bold**,` in the Markdown editor. Each part
now has its own. And one character whose parts are in two styles takes the slant
and the weight of the first.

`tests/shaped_runs.rs` compares kept glyphs with newly shaped ones and checks the
attribute list and the shortcut for directions; `tests/bidi_paragraphs.rs` checks
the characters that end a paragraph (`mise run test:contracts`). Remove this patch
when upstream keeps shaped runs by itself.

Word-step boundaries (`previous_word_boundary`, `next_word_boundary`)

`Motion::PreviousWord` and `Motion::NextWord` previously searched
`unicode_word_indices()`, which skips punctuation entirely (so Ctrl+Backspace
after `"foo -> "` deleted `"foo -> "` at once, and `"hello, world!"` deleted
`"world!"`). `edit::previous_word_boundary` and `edit::next_word_boundary` skip
horizontal whitespace on the current line and then cross either one UAX #29 word
or one contiguous run of punctuation/symbols, stopping at line breaks. Both
`Buffer::cursor_motion` and libcosmic's `TextInput` `Value` call these helpers so
single-line inputs and multi-line editors agree on every word boundary.

A selection that holds nothing (`Editor::delete_selection`)

A double or triple click on an empty line leaves a word or line selection with
no text in it. `delete_selection` reported that as deleted, so Backspace and
Delete did nothing. It now clears such a selection and returns `false`, and the
key takes the character beside the cursor.
