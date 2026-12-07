//! Regressions for cagents #1473 / cosmic-text PR #535.
//!
//! Use bundled fonts and an empty database so host font installation and
//! fallback order cannot change the word boundaries under test.
use cosmic_text::{
    Action, Attrs, AttrsList, Buffer, Cursor, Edit, Editor, Ellipsize, EllipsizeHeightLimit,
    Family, FontSystem, Hinting, LayoutLine, Metrics, Selection, ShapeBuffer, ShapeLine, Shaping,
    Wrap, fontdb,
};
use std::{collections::HashSet, ops::Range};

fn font_system() -> FontSystem {
    let mut db = fontdb::Database::new();
    db.load_font_data(
        include_bytes!("../../libcosmic/res/open-sans/OpenSans-Regular.ttf").to_vec(),
    );
    db.load_font_data(include_bytes!("fonts/NotoSansHebrew.ttf").to_vec());
    FontSystem::new_with_locale_and_db("en-US".into(), db)
}

fn layout(line: &ShapeLine, width: f32, wrap: Wrap, ellipsize: Ellipsize) -> Vec<LayoutLine> {
    let mut lines = Vec::new();
    line.layout_to_buffer(
        &mut ShapeBuffer::default(),
        18.0,
        Some(width),
        wrap,
        ellipsize,
        None,
        &mut lines,
        None,
        Hinting::Disabled,
    );
    lines
}

fn wrapped_editor(text: &str) -> Editor<'static> {
    let mut buffer = Buffer::new_empty(Metrics::new(14.0, 20.0));
    buffer.set_size(Some(660.0), Some(180.0));
    buffer.set_text(
        text,
        &Attrs::new().family(Family::Name("Open Sans")),
        Shaping::Advanced,
        None,
    );
    Editor::new(buffer)
}

fn json_draft(records: usize) -> String {
    use std::fmt::Write as _;

    let mut text = String::from("[");
    for id in 0..records {
        if id != 0 {
            text.push(',');
        }
        write!(
            text,
            r#"{{"id":{id},"status":"ready","value":"config-abcd1234"}}"#,
        )
        .unwrap();
    }
    text.push(']');
    text
}

/// Headless version of the long wrapped composer edit in cagents #5200.
#[test]
#[ignore = "performance measurement; run with --release --ignored --nocapture"]
fn measure_small_edits_to_a_wrapped_json_draft() {
    use std::time::{Duration, Instant};

    fn summary(samples: &mut [Duration]) -> (f64, f64, f64) {
        samples.sort_unstable();
        let milliseconds = |duration: Duration| duration.as_secs_f64() * 1_000.0;
        (
            milliseconds((samples[samples.len() / 2 - 1] + samples[samples.len() / 2]) / 2),
            milliseconds(samples[0]),
            milliseconds(samples[samples.len() - 1]),
        )
    }

    let text = json_draft(4_000);
    let mut fonts = font_system();
    let actions = [
        Action::Insert('x'),
        Action::Insert('y'),
        Action::Insert('z'),
        Action::Backspace,
        Action::Backspace,
        Action::Backspace,
    ];
    let cases = [
        ("long JSON", text.as_str()),
        (
            "short ASCII",
            "Show how to compare the old and new output without truncating either version.",
        ),
        (
            "short Unicode",
            "Compare café and cafe\u{301} with the sample Hebrew label שָׁלוֹם.",
        ),
    ];
    for (label, text) in cases {
        for (position, offset) in [("start", 0), ("end", text.len())] {
            let mut editor = wrapped_editor(text);
            editor.set_cursor(Cursor::new(0, offset));
            editor.shape_as_needed(&mut fonts, false);

            let mut total = Vec::with_capacity(actions.len() * 2);
            let mut shaping = Vec::with_capacity(actions.len() * 2);
            for action in actions.into_iter().cycle().take(actions.len() * 2) {
                let start = Instant::now();
                editor.action(&mut fonts, action);
                let shape_start = Instant::now();
                editor.with_buffer_mut(|buffer| {
                    let line = buffer.line_shape(&mut fonts, 0).unwrap();
                    std::hint::black_box(line);
                });
                shaping.push(shape_start.elapsed());
                editor.shape_as_needed(&mut fonts, false);
                total.push(start.elapsed());
            }
            editor.with_buffer(|buffer| assert_eq!(buffer.lines[0].text(), text));
            let (total_p50, total_min, total_max) = summary(&mut total);
            let (shape_p50, shape_min, shape_max) = summary(&mut shaping);
            eprintln!(
                "{label}, {} bytes, {position}: total {total_p50:.3} ms ({total_min:.3}–{total_max:.3}), shape {shape_p50:.3} ms ({shape_min:.3}–{shape_max:.3})",
                text.len(),
            );
        }
    }
}

fn replace_editor_text(
    editor: &mut Editor<'_>,
    expected: &mut String,
    range: Range<usize>,
    replacement: &str,
) {
    editor.start_change();
    editor.delete_range(Cursor::new(0, range.start), Cursor::new(0, range.end));
    let cursor = editor.insert_at(Cursor::new(0, range.start), replacement, None);
    assert!(editor.finish_change().is_some());
    editor.set_cursor(cursor);
    expected.replace_range(range, replacement);
}

fn assert_same_editor_layout(
    fonts: &mut FontSystem,
    edited: &mut Editor<'_>,
    text: &str,
    width: f32,
) {
    let cursor = edited.cursor();
    let mut rebuilt = wrapped_editor(text);
    rebuilt.set_cursor(cursor);
    edited.with_buffer_mut(|buffer| buffer.set_size(Some(width), Some(180.0)));
    rebuilt.with_buffer_mut(|buffer| buffer.set_size(Some(width), Some(180.0)));
    edited.shape_as_needed(fonts, false);
    rebuilt.shape_as_needed(fonts, false);
    edited.with_buffer_mut(|actual| {
        rebuilt.with_buffer_mut(|expected| {
            assert_eq!(actual.lines[0].text(), expected.lines[0].text());
            assert_eq!(actual.lines[0].ending(), expected.lines[0].ending());
            assert_eq!(
                actual.layout_cursor(fonts, cursor),
                expected.layout_cursor(fonts, cursor)
            );
            let actual = actual.line_layout(fonts, 0).unwrap();
            let expected = expected.line_layout(fonts, 0).unwrap();
            assert_eq!(actual.len(), expected.len());
            for (a, e) in actual.iter().zip(expected) {
                assert_eq!(
                    (a.w, a.max_ascent, a.max_descent, a.line_height_opt),
                    (e.w, e.max_ascent, e.max_descent, e.line_height_opt)
                );
                assert_eq!(a.decorations, e.decorations);
                assert_eq!(a.glyphs.len(), e.glyphs.len());
                for (a, e) in a.glyphs.iter().zip(&e.glyphs) {
                    assert_eq!(
                        (a.start, a.end, a.font_id, a.glyph_id, a.level),
                        (e.start, e.end, e.font_id, e.glyph_id, e.level)
                    );
                    assert_eq!(
                        [a.x, a.y, a.w, a.x_offset, a.y_offset, a.font_size],
                        [e.x, e.y, e.w, e.x_offset, e.y_offset, e.font_size]
                    );
                }
            }
        });
    });
}

#[test]
fn wrapped_editor_edits_match_reshaping_from_fresh_text() {
    let mut fonts = font_system();
    let mut text = format!("ffiAV-{}\r\nAnother line", json_draft(320));
    let mut editor = wrapped_editor(&text);
    editor.shape_as_needed(&mut fonts, false);

    replace_editor_text(&mut editor, &mut text, 1..3, "TI");
    let end = text.find('\r').unwrap();
    replace_editor_text(&mut editor, &mut text, end..end, "more");
    assert_same_editor_layout(&mut fonts, &mut editor, &text, 660.0);

    let config = text.find("config").unwrap();
    replace_editor_text(&mut editor, &mut text, config..config + 3, "ff");
    assert_same_editor_layout(&mut fonts, &mut editor, &text, 311.0);

    replace_editor_text(&mut editor, &mut text, 0..0, "e\u{301} ד\t");
    assert_same_editor_layout(&mut fonts, &mut editor, &text, 311.0);

    let mut text = "ffiAAVV".repeat(2_500);
    let mut editor = wrapped_editor(&text);
    editor.shape_as_needed(&mut fonts, false);
    replace_editor_text(&mut editor, &mut text, 4..6, "fi");
    assert_same_editor_layout(&mut fonts, &mut editor, &text, 660.0);
}

fn glyph_buffers(
    editor: &mut Editor<'_>,
    fonts: &mut FontSystem,
    bytes: &Range<usize>,
) -> HashSet<(usize, usize)> {
    editor.with_buffer_mut(|buffer| {
        buffer
            .line_shape(fonts, 0)
            .unwrap()
            .spans
            .iter()
            .flat_map(|span| &span.words)
            .filter(|word| {
                word.glyphs
                    .first()
                    .is_some_and(|first| first.start >= bytes.start)
                    && word.glyphs.last().is_some_and(|last| last.end <= bytes.end)
            })
            .map(|word| (word.glyphs.as_ptr() as usize, word.glyphs.capacity()))
            .collect()
    })
}

#[test]
fn replacing_a_large_wrapped_selection_recycles_its_glyph_buffers() {
    let mut fonts = font_system();
    let text = json_draft(1_000);
    let mut editor = wrapped_editor(&text);
    let record_start = |record| text.match_indices(r#"{"id":"#).nth(record).unwrap().0;
    let range = record_start(50)..record_start(950);
    let previous_glyphs = glyph_buffers(&mut editor, &mut fonts, &range);
    assert!(!previous_glyphs.is_empty());

    let replacement = text[range.clone()].replace(r#""status":"ready""#, r#""status":"stale""#);
    let start = Cursor::new(0, range.start);
    let end = Cursor::new(0, range.end);
    editor.set_cursor(end);
    editor.set_selection(Selection::Normal(start));
    editor.start_change();
    editor.insert_string(&replacement, None);
    let mut change = editor.finish_change().unwrap();

    assert_eq!(editor.cursor(), end);
    assert_eq!(editor.selection(), Selection::None);
    let [deletion, insertion] = change.items.as_slice() else {
        panic!("replacing the selection records a deletion and an insertion");
    };
    assert_eq!((deletion.start, deletion.end), (start, end));
    assert_eq!((insertion.start, insertion.end), (start, end));
    assert!(!deletion.insert && insertion.insert);
    assert!(deletion.breaks.is_empty() && insertion.breaks.is_empty());
    assert_eq!(deletion.text, text[range.clone()]);
    assert_eq!(insertion.text, replacement);

    let current_glyphs = glyph_buffers(&mut editor, &mut fonts, &range);
    assert!(
        current_glyphs == previous_glyphs,
        "reshaping equal-size words keeps their glyph buffers and capacities"
    );

    let mut expected = text.clone();
    expected.replace_range(range, &replacement);
    assert_same_editor_layout(&mut fonts, &mut editor, &expected, 311.0);
    change.reverse();
    assert!(editor.apply_change(&change));
    assert_same_editor_layout(&mut fonts, &mut editor, &text, 311.0);
}

#[test]
fn editing_one_byte_recycles_the_oversized_word_it_changes() {
    let mut fonts = font_system();
    let word_len = 40_000;
    let mut text = format!("{} other words", "a".repeat(word_len));
    let mut editor = wrapped_editor(&text);
    let bytes = 0..word_len;
    let before = glyph_buffers(&mut editor, &mut fonts, &bytes);
    assert_eq!(before.len(), 1, "the first word must be unbroken");

    replace_editor_text(&mut editor, &mut text, 10_000..10_001, "b");
    assert!(
        glyph_buffers(&mut editor, &mut fonts, &bytes) == before,
        "reshaping the word fills its existing glyph buffer"
    );
    assert_same_editor_layout(&mut fonts, &mut editor, &text, 660.0);
}

#[test]
fn shortening_a_wrapped_word_releases_its_oversized_buffer() {
    let prefix = "keep ".repeat(4_000);
    let text = format!("{prefix}{}", "a".repeat(40_000));
    for replacement in ["", "b"] {
        let mut fonts = font_system();
        let mut editor = wrapped_editor(&text);
        let whole_word = prefix.len()..text.len();
        let initial = glyph_buffers(&mut editor, &mut fonts, &whole_word);
        assert!(
            initial
                .iter()
                .any(|&(_, capacity)| capacity >= whole_word.len()),
            "fixture must shape the old oversized word"
        );

        let mut expected = text.clone();
        replace_editor_text(
            &mut editor,
            &mut expected,
            (prefix.len() + 3)..text.len(),
            replacement,
        );
        let shortened_word = prefix.len()..expected.len();
        let remaining = glyph_buffers(&mut editor, &mut fonts, &shortened_word);
        assert_eq!(remaining.len(), 1);
        assert!(
            remaining.iter().all(|&(_, capacity)| capacity <= 16),
            "shortening the word releases its old large glyph allocation"
        );
        assert_same_editor_layout(&mut fonts, &mut editor, &expected, 660.0);
    }
}

#[test]
fn splitting_a_wrapped_word_releases_its_oversized_buffer() {
    let mut fonts = font_system();
    let prefix = "keep ".repeat(4_000);
    let text = format!("{prefix}{}", "a".repeat(40_000));
    let mut editor = wrapped_editor(&text);
    let whole_word = prefix.len()..text.len();
    let initial = glyph_buffers(&mut editor, &mut fonts, &whole_word);
    assert_eq!(initial.len(), 1, "the original word must be unbroken");
    assert!(
        initial
            .iter()
            .all(|&(_, capacity)| capacity >= whole_word.len())
    );
    let prefix_range = 0..prefix.len();
    let unchanged = glyph_buffers(&mut editor, &mut fonts, &prefix_range);

    let start = Cursor::new(0, whole_word.start + 3);
    let end = Cursor::new(0, whole_word.end - 3);
    editor.set_cursor(end);
    editor.set_selection(Selection::Normal(start));
    editor.start_change();
    editor.insert_string(" ", None);
    let mut change = editor.finish_change().unwrap();
    assert_eq!(editor.cursor(), Cursor::new(0, start.index + 1));

    let expected = format!("{prefix}aaa aaa");
    let split_words = prefix.len()..expected.len();
    let active = glyph_buffers(&mut editor, &mut fonts, &split_words);
    assert_eq!(
        active.len(),
        3,
        "both short words and the space must be shaped"
    );
    let largest = active.iter().map(|&(_, capacity)| capacity).max().unwrap();
    assert!(
        largest <= 16,
        "short words retained a glyph capacity of {largest}"
    );
    assert!(glyph_buffers(&mut editor, &mut fonts, &prefix_range) == unchanged);
    assert_same_editor_layout(&mut fonts, &mut editor, &expected, 311.0);

    change.reverse();
    assert!(editor.apply_change(&change));
    assert_same_editor_layout(&mut fonts, &mut editor, &text, 311.0);
}

#[test]
fn long_ascii_wrap_keeps_a_single_span_without_reserving_one_per_byte() {
    let mut fonts = font_system();
    let attrs = AttrsList::new(&Attrs::new().family(Family::Name("Open Sans")));
    let text = "\t123 {\"status\":\"ready\",\"value\":\"a-b_c\"}".repeat(512);
    let shaped = ShapeLine::new(&mut fonts, &text, &attrs, Shaping::Advanced, 8);
    assert!(!shaped.rtl);
    assert_eq!(shaped.spans.len(), 1);
    assert!(
        shaped.spans.capacity() < text.len(),
        "a single text run should not reserve a span per source byte"
    );

    let lines = layout(&shaped, 180.0, Wrap::WordOrGlyph, Ellipsize::None);
    assert!(lines.len() > 100);
    let glyphs = lines.iter().flat_map(|line| &line.glyphs);
    assert_eq!(
        glyphs
            .filter(|glyph| glyph.start != glyph.end)
            .last()
            .unwrap()
            .end,
        text.len(),
        "wrapping preserves the final source byte"
    );
}

#[test]
fn last_ellipsized_line_starts_where_ordinary_wrapping_starts() {
    let mut fonts = font_system();
    let attrs = AttrsList::new(&Attrs::new().family(Family::Name("Open Sans")));
    // Pure RTL runs use the same congruent-direction path as pure LTR.
    // Mixed runs also exercise the reverse traversal of incongruent spans.
    let cases = [
        "Pack my box with five dozen liquor jugs. Sphinx of black quartz, judge my vow.",
        "Pack  my  box  with  five  dozen  liquor  jugs.  Sphinx  of  black  quartz.",
        "שלום עולם שלום עולם שלום עולם שלום עולם שלום עולם שלום עולם שלום עולם שלום עולם",
        "Title שלום עולם שלום עולם שלום עולם שלום עולם שלום עולם שלום עולם שלום עולם ending words",
        "שלום title words with many more words that cross several line breaks and continue שלום עולם",
    ];
    for text in cases {
        let shaped = ShapeLine::new(&mut fonts, text, &attrs, Shaping::Advanced, 8);
        for wrap in [Wrap::Word, Wrap::WordOrGlyph] {
            for width in [110.0, 180.0] {
                let ordinary = layout(&shaped, width, wrap, Ellipsize::None);
                for line_count in [2, 3] {
                    assert!(ordinary.len() > line_count, "fixture must overflow: {text}");
                    let limited = layout(
                        &shaped,
                        width,
                        wrap,
                        Ellipsize::End(EllipsizeHeightLimit::Lines(line_count)),
                    );
                    assert_eq!(limited.len(), line_count);
                    let expected = &ordinary[line_count - 1];
                    let actual = &limited[line_count - 1];
                    let first_source_byte = |line: &LayoutLine| {
                        line.glyphs
                            .iter()
                            .filter(|g| g.start != g.end)
                            .map(|g| g.start)
                            .min()
                            .unwrap()
                    };
                    let expected_start = first_source_byte(expected);
                    assert_eq!(
                        first_source_byte(actual),
                        expected_start,
                        "separator from the preceding line leaked into {wrap:?}, width {width}, line {line_count}: {text}",
                    );
                    // Compare the anchor for single-direction text. In mixed
                    // runs, removing a suffix can legitimately move a retained
                    // glyph when the shortened bidi run is reordered.
                    let expected_glyph = expected
                        .glyphs
                        .iter()
                        .find(|g| g.start == expected_start)
                        .unwrap();
                    let actual_glyph = actual
                        .glyphs
                        .iter()
                        .find(|g| g.start == expected_start && g.start != g.end)
                        .unwrap();
                    if shaped
                        .spans
                        .iter()
                        .all(|span| span.level.is_rtl() == shaped.rtl)
                    {
                        assert!(
                            (expected_glyph.x - actual_glyph.x).abs() < 0.01,
                            "first glyph shifted for {wrap:?}, width {width}, line {line_count}: {text}"
                        );
                    }
                    assert!(
                        actual
                            .glyphs
                            .iter()
                            .all(|g| g.x.is_finite() && g.w.is_finite())
                    );
                    assert!(
                        actual.glyphs.iter().any(|g| g.start == g.end),
                        "fixture must show an ellipsis"
                    );
                }
            }
        }
    }
}

#[test]
fn authored_leading_spaces_are_preserved() {
    let mut fonts = font_system();
    let text = "   This title starts with intentional spaces and continues for several wrapped lines of text";
    let attrs = AttrsList::new(&Attrs::new().family(Family::Name("Open Sans")));
    let shaped = ShapeLine::new(&mut fonts, text, &attrs, Shaping::Advanced, 8);
    let ordinary = layout(&shaped, 180.0, Wrap::WordOrGlyph, Ellipsize::None);
    for line_count in [1, 2, 3] {
        let limited = layout(
            &shaped,
            180.0,
            Wrap::WordOrGlyph,
            Ellipsize::End(EllipsizeHeightLimit::Lines(line_count)),
        );
        let first_word = text.find("This").unwrap();
        let glyph = |line: &LayoutLine| {
            line.glyphs
                .iter()
                .find(|g| g.start == first_word)
                .unwrap()
                .x
        };
        assert_eq!(limited[0].glyphs[0].start, 0);
        assert!(glyph(&limited[0]) > 0.0);
        assert_eq!(glyph(&limited[0]), glyph(&ordinary[0]));
    }
}

#[test]
fn an_overflowing_separator_stays_out_of_the_last_ellipsized_line() {
    let mut fonts = font_system();
    let attrs = AttrsList::new(&Attrs::new().family(Family::Name("Open Sans")));
    // A word wider than the line is retained whole under Word wrapping. Its
    // following separator then overflows alone, rather than with the next
    // word. Repeated blanks exercise the same boundary at ordinary widths.
    for text in [
        "Supercalifragilisticexpialidocious and then more words that wrap across several lines",
        "Pack my box   with five dozen   liquor jugs. Sphinx of black quartz, judge my vow.",
    ] {
        let shaped = ShapeLine::new(&mut fonts, text, &attrs, Shaping::Advanced, 8);
        for wrap in [Wrap::Word, Wrap::WordOrGlyph] {
            for width in [60.0, 88.0, 110.0, 180.0] {
                let ordinary = layout(&shaped, width, wrap, Ellipsize::None);
                for count in [2, 3] {
                    if ordinary.len() <= count {
                        continue;
                    }
                    let limited = layout(
                        &shaped,
                        width,
                        wrap,
                        Ellipsize::End(EllipsizeHeightLimit::Lines(count)),
                    );
                    assert_eq!(limited.len(), count);
                    let start = |line: &LayoutLine| {
                        line.glyphs
                            .iter()
                            .filter(|glyph| glyph.start != glyph.end)
                            .map(|glyph| glyph.start)
                            .min()
                            .unwrap()
                    };
                    assert_eq!(
                        start(&limited[count - 1]),
                        start(&ordinary[count - 1]),
                        "overflowing separator: {wrap:?}, width {width}, count {count}: {text}"
                    );
                }
            }
        }
    }
}

#[test]
fn height_limited_ellipsis_keeps_wrapped_boundaries_in_both_text_directions() {
    let mut fonts = font_system();
    let attrs = AttrsList::new(&Attrs::new().family(Family::Name("Open Sans")));
    // Height limits take a separate admission path from line-count limits.
    // Include overwide words in both congruent and reversed bidi spans, plus
    // authored indentation that must remain on the first, unelided line.
    for text in [
        "   Supercalifragilisticexpialidocious and then more words that wrap across several lines",
        "   שלוםשלוםשלוםשלוםשלוםשלום עולם ועוד מילים ועוד מילים ועוד מילים ועוד מילים",
        "שלום Supercalifragilisticexpialidocious and then more words שלום עולם שלום עולם",
    ] {
        let shaped = ShapeLine::new(&mut fonts, text, &attrs, Shaping::Advanced, 8);
        for wrap in [Wrap::Word, Wrap::WordOrGlyph] {
            for width in [60.0, 110.0, 180.0] {
                let ordinary = layout(&shaped, width, wrap, Ellipsize::None);
                for count in [2, 3] {
                    if ordinary.len() <= count {
                        continue;
                    }
                    let limited = layout(
                        &shaped,
                        width,
                        wrap,
                        Ellipsize::End(EllipsizeHeightLimit::Height(18.0 * count as f32)),
                    );
                    assert_eq!(limited.len(), count);
                    // Preceding rows have not been elided or re-ordered. Their
                    // original source clusters and positions must be identical.
                    for (actual, expected) in
                        limited[..count - 1].iter().zip(&ordinary[..count - 1])
                    {
                        let geometry = |line: &LayoutLine| {
                            line.glyphs
                                .iter()
                                .map(|glyph| (glyph.start, glyph.end, glyph.x, glyph.w))
                                .collect::<Vec<_>>()
                        };
                        assert_eq!(geometry(actual), geometry(expected));
                    }
                    let source_start = |line: &LayoutLine| {
                        line.glyphs
                            .iter()
                            .filter(|glyph| glyph.start != glyph.end)
                            .map(|glyph| glyph.start)
                            .min()
                            .expect("the fixture retains text before its ellipsis")
                    };
                    assert_eq!(
                        source_start(&limited[count - 1]),
                        source_start(&ordinary[count - 1]),
                        "height-limited boundary: {wrap:?}, width {width}, count {count}: {text}"
                    );
                    assert!(
                        limited[count - 1]
                            .glyphs
                            .iter()
                            .any(|glyph| glyph.start == glyph.end),
                        "height-limited fixture must show an ellipsis"
                    );
                    assert!(limited.iter().flat_map(|line| &line.glyphs).all(|glyph| {
                        glyph.x.is_finite() && glyph.y.is_finite() && glyph.w.is_finite()
                    }));
                }
            }
        }
    }
}

#[test]
fn ellipsizing_inside_a_reversed_word_measures_only_its_remaining_glyphs() {
    let mut fonts = font_system();
    let attrs = AttrsList::new(&Attrs::new().family(Family::Name("Open Sans")));
    let ellipsis = ShapeLine::new(&mut fonts, "\u{2026}", &attrs, Shaping::Advanced, 8);
    let ellipsis_width = layout(&ellipsis, 500.0, Wrap::None, Ellipsize::None)[0]
        .glyphs
        .iter()
        .map(|glyph| glyph.w)
        .sum::<f32>();
    // The first strong character sets the paragraph direction; the long
    // unbroken word is in the opposite direction. The last admitted row starts
    // inside that word rather than at one of its word boundaries.
    for text in [
        "A שלוםשלוםשלוםשלוםשלוםשלוםשלוםשלוםשלוםשלוםשלוםשלוםשלוםשלוםשלוםשלוםשלוםשלוםשלוםשלום",
        "א SupercalifragilisticexpialidociousSupercalifragilisticexpialidociousSupercalifragilisticexpialidocious",
    ] {
        let shaped = ShapeLine::new(&mut fonts, text, &attrs, Shaping::Advanced, 8);
        assert!(
            shaped
                .spans
                .iter()
                .any(|span| span.level.is_rtl() != shaped.rtl)
        );
        for wrap in [Wrap::Glyph, Wrap::WordOrGlyph] {
            // The smallest width reserves all but a fraction of a pixel for
            // the ellipsis, so no remaining text glyph can fit. This also
            // exercises the empty partial-word range without an inverted slice.
            for width in [ellipsis_width + 0.01, 60.0, 110.0] {
                let ordinary = layout(&shaped, width, wrap, Ellipsize::None);
                for count in [2, 3] {
                    assert!(ordinary.len() > count);
                    for limit in [
                        EllipsizeHeightLimit::Lines(count),
                        EllipsizeHeightLimit::Height(18.0 * count as f32),
                    ] {
                        let limited = layout(&shaped, width, wrap, Ellipsize::End(limit));
                        assert_eq!(limited.len(), count);
                        let last = &limited[count - 1];
                        assert!(
                            last.glyphs.iter().any(|glyph| glyph.start == glyph.end),
                            "missing ellipsis inside reversed word: {wrap:?}, {width}, {count}: {text}"
                        );
                        let actual_width = last.glyphs.iter().map(|glyph| glyph.w).sum::<f32>();
                        assert!(
                            actual_width <= width + 0.01,
                            "remaining word escaped its measured width: {actual_width} > {width}"
                        );
                        for glyph in &last.glyphs {
                            assert!(glyph.x.is_finite() && glyph.w.is_finite());
                            assert!(glyph.start <= glyph.end && glyph.end <= text.len());
                            assert!(text.is_char_boundary(glyph.start));
                            assert!(text.is_char_boundary(glyph.end));
                            if glyph.start != glyph.end {
                                assert!(
                                    ordinary[count - 1].glyphs.iter().any(|expected| {
                                        expected.start == glyph.start && expected.end == glyph.end
                                    }),
                                    "a glyph from another wrapped row leaked into the ellipsis row"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}
