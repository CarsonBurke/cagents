use cosmic_text::{Attrs, Buffer, FontSystem, Metrics, Shaping};

// Test for https://github.com/pop-os/cosmic-text/issues/364
//
// Empty lines at the start/end of a span should use that span's line height,
// not the buffer's default line height.
#[test]
fn empty_lines_use_span_metrics() {
    let mut font_system = FontSystem::new();

    let metrics = Metrics::new(32.0, 44.0);
    let mut buffer = Buffer::new(&mut font_system, metrics);
    let mut buffer = buffer.borrow_with(&mut font_system);

    let attrs = Attrs::new();
    let small_attrs = attrs.clone().metrics(Metrics::relative(8.0, 1.2));

    // The empty lines from \n\n at start and end should use 8.0 * 1.2 = 9.6 line height.
    // All newlines are inside the small_attrs span so the empty lines are clearly within it.
    buffer.set_rich_text(
        [
            ("Before", attrs.clone()),
            ("\n\n\nSmall\n\n", small_attrs),
            ("After", attrs.clone()),
        ],
        &attrs,
        Shaping::Advanced,
        None,
    );
    buffer.set_size(Some(500.0), Some(500.0));

    let line_heights: Vec<f32> = buffer.layout_runs().map(|run| run.line_height).collect();

    // line_heights should be:
    // [0] "Before"   -> 44.0 (buffer default)
    // [1] "" (empty)  -> 9.6  (small span metrics: 8.0 * 1.2)
    // [2] "" (empty)  -> 9.6  (small span metrics: 8.0 * 1.2)
    // [3] "Small"     -> 9.6  (small span metrics from glyphs)
    // [4] "" (empty)  -> 9.6  (small span metrics: 8.0 * 1.2)
    // [5] "After"     -> 44.0 (buffer default)
    assert_eq!(
        line_heights.len(),
        6,
        "expected 6 layout runs, got {}",
        line_heights.len()
    );
    assert!(
        (line_heights[0] - 44.0).abs() < 0.1,
        "line 0 should use buffer default: {}",
        line_heights[0]
    );
    assert!(
        (line_heights[1] - 9.6).abs() < 0.1,
        "line 1 (empty) should use span metrics: {}",
        line_heights[1]
    );
    assert!(
        (line_heights[2] - 9.6).abs() < 0.1,
        "line 2 (empty) should use span metrics: {}",
        line_heights[2]
    );
    assert!(
        (line_heights[4] - 9.6).abs() < 0.1,
        "line 4 (empty) should use span metrics: {}",
        line_heights[4]
    );
    assert!(
        (line_heights[5] - 44.0).abs() < 0.1,
        "line 5 should use buffer default: {}",
        line_heights[5]
    );
}

// A visual line holding only smaller text, such as a line of inline code set
// a size below the prose around it but on the prose's line height, keeps the
// baseline of the lines around it: every line reserves the default font's
// ascent and descent, like CSS's strut (cagents#3002).
#[test]
fn a_line_of_only_smaller_text_keeps_the_paragraph_baseline() {
    use cosmic_text::Family;

    let mut font_system = FontSystem::new();
    let mut buffer = Buffer::new(&mut font_system, Metrics::new(14.0, 19.6));
    let mut buffer = buffer.borrow_with(&mut font_system);
    let attrs = Attrs::new();
    let code = attrs
        .clone()
        .family(Family::Monospace)
        .metrics(Metrics::new(12.6, 19.6));
    buffer.set_rich_text(
        [
            ("Prose before\n", attrs.clone()),
            ("[features].multi_agent_v2", code.clone()),
            ("\nprose with ", attrs.clone()),
            ("code", code),
            (" after", attrs.clone()),
        ],
        &attrs,
        Shaping::Advanced,
        None,
    );
    buffer.set_size(Some(500.0), None);

    let baselines: Vec<f32> = buffer
        .layout_runs()
        .map(|run| run.line_y - run.line_top)
        .collect();
    assert_eq!(baselines.len(), 3);
    for baseline in &baselines {
        assert!(
            (baseline - baselines[0]).abs() < 0.01,
            "every line shares the prose baseline: {baselines:?}"
        );
    }
}

// A line whose spans set a line height too short for the default font is
// sized by those spans, not by the paragraph's default, so it keeps centring
// on its own glyphs rather than reserving a strut that would push them out of
// the line box.
#[test]
fn a_line_sized_shorter_than_the_default_font_keeps_its_own_centre() {
    let mut font_system = FontSystem::new();
    let mut buffer = Buffer::new(&mut font_system, Metrics::new(32.0, 44.0));
    let attrs = Attrs::new();
    let small = attrs.clone().metrics(Metrics::new(10.0, 14.0));
    buffer.set_rich_text([("small text", small)], &attrs, Shaping::Advanced, None);
    buffer.set_size(Some(500.0), None);
    buffer.shape_until_scroll(&mut font_system, false);

    let run = buffer.layout_runs().next().expect("one line");
    assert_eq!(run.line_height, 14.0);
    let glyph = &run.glyphs[0];
    let font = font_system
        .get_font(glyph.font_id, glyph.font_weight)
        .expect("shaped font");
    let metrics = font.metrics();
    let em = f32::from(metrics.units_per_em);
    let (ascent, descent) = (metrics.ascent / em * 10.0, -metrics.descent / em * 10.0);
    let centred = (14.0 - (ascent + descent)) / 2.0 + ascent;
    let baseline = run.line_y - run.line_top;
    assert!(
        (baseline - centred).abs() < 0.01,
        "baseline {baseline} against {centred}"
    );
}

// Inline padding is laid out at a span's start and end, inside its edge
// glyphs' boxes, and moves the text after it (cagents#3002).
#[test]
fn inline_padding_lays_out_room_at_both_edges_of_a_span() {
    let mut font_system = FontSystem::new();
    let mut buffer = Buffer::new(&mut font_system, Metrics::new(20.0, 28.0));
    let attrs = Attrs::new();
    let mut layout = |padded: Attrs<'_>| {
        buffer.set_rich_text(
            [
                ("a ", attrs.clone().metadata(0)),
                ("code", padded.metadata(1)),
                (". b", attrs.clone().metadata(2)),
            ],
            &attrs,
            Shaping::Advanced,
            None,
        );
        buffer.set_size(Some(500.0), None);
        buffer.shape_until_scroll(&mut font_system, false);
        let run = buffer.layout_runs().next().expect("one line");
        run.glyphs
            .iter()
            .map(|glyph| (glyph.metadata, glyph.x, glyph.w, glyph.x_offset))
            .collect::<Vec<_>>()
    };
    let plain = layout(attrs.clone());
    let padded = layout(attrs.clone().inline_padding(0.25));
    let room = 0.25 * 20.0;
    let code = |glyphs: &[(usize, f32, f32, f32)]| {
        glyphs
            .iter()
            .copied()
            .filter(|glyph| glyph.0 == 1)
            .collect::<Vec<_>>()
    };
    let (before, after) = (code(&plain), code(&padded));
    assert_eq!(before.len(), 4);
    // The first letter's box starts where it did and draws past the room.
    assert_eq!(after[0].1, before[0].1);
    assert!((after[0].2 - before[0].2 - room).abs() < 0.01);
    assert!((after[0].3 * 20.0 - room).abs() < 0.01);
    // Middle letters only move along; the last one gains the closing room.
    for (before, after) in before.iter().zip(&after).skip(1) {
        assert!((after.1 - before.1 - room).abs() < 0.01);
        assert_eq!(after.3, before.3);
    }
    assert!((after[3].2 - before[3].2 - room).abs() < 0.01);
    // The text after the span moves by both edges.
    let period =
        |glyphs: &[(usize, f32, f32, f32)]| glyphs.iter().find(|glyph| glyph.0 == 2).unwrap().1;
    assert!((period(&padded) - period(&plain) - 2.0 * room).abs() < 0.01);
}

fn padded_layout(
    font_system: &mut FontSystem,
    parts: [(&str, bool); 3],
    padding: f32,
) -> (Vec<(usize, usize, f32, f32, f32)>, f32) {
    let mut buffer = Buffer::new(font_system, Metrics::new(20.0, 28.0));
    let attrs = Attrs::new();
    let spans = parts.map(|(text, padded)| {
        let span = attrs.clone().metadata(usize::from(padded));
        (
            text,
            if padded {
                span.inline_padding(padding)
            } else {
                span
            },
        )
    });
    buffer.set_rich_text(spans, &attrs, Shaping::Advanced, None);
    buffer.set_size(Some(1000.0), None);
    buffer.shape_until_scroll(font_system, false);
    let run = buffer.layout_runs().next().expect("one line");
    let glyphs = run
        .glyphs
        .iter()
        .map(|glyph| (glyph.start, glyph.end, glyph.x, glyph.w, glyph.x_offset))
        .collect();
    (glyphs, run.line_w)
}

// A padded span in the same font as its neighbours is shaped in a run of its
// own, so a ligature cannot cross its edge and swallow the room.
#[test]
fn inline_padding_survives_a_same_font_ligature_edge() {
    let mut font_system = FontSystem::new();
    let parts = [("of", false), ("fice", true), (" b", false)];
    let (plain, plain_w) = padded_layout(&mut font_system, parts, 0.0);
    let (padded, padded_w) = padded_layout(&mut font_system, parts, 0.25);
    let room = 0.25 * 20.0;
    let first = padded
        .iter()
        .find(|glyph| glyph.0 == 2)
        .expect("a glyph at the edge");
    assert!((first.4 * 20.0 - room).abs() < 0.01, "{padded:?}");
    assert!(padded.iter().any(|glyph| glyph.1 == 6), "{padded:?}");
    // Zero padding still breaks the run, so the widths compare like for like.
    assert!(
        (padded_w - plain_w - 2.0 * room).abs() < 0.01,
        "{plain:?} {padded:?}"
    );
}

// In a right-to-left paragraph, left-to-right code keeps its room on its own
// edges: its logical first glyph draws past the room on its left.
#[test]
fn inline_padding_of_ltr_code_in_an_rtl_paragraph() {
    let mut font_system = FontSystem::new();
    let parts = [("שלום ", false), ("code", true), (" עולם", false)];
    let start = "שלום ".len();
    let (_, plain_w) = padded_layout(&mut font_system, parts, 0.0);
    let (padded, padded_w) = padded_layout(&mut font_system, parts, 0.25);
    let room = 0.25 * 20.0;
    let first = padded
        .iter()
        .find(|glyph| glyph.0 == start)
        .expect("the code's first glyph");
    assert!((first.4 * 20.0 - room).abs() < 0.01, "{padded:?}");
    assert!((padded_w - plain_w - 2.0 * room).abs() < 0.01);
}

// A name too long for a line breaks after a separator rather than two letters
// from its end, and inside a part of it only where the part is too long too.
#[test]
fn a_long_name_in_code_breaks_after_its_separators() {
    let mut font_system = FontSystem::new();
    let attrs = Attrs::new();
    // The lines of `text` where there is room for `fits` and a pixel more.
    let mut lines = |text: &str, padding: f32, fits: &str| {
        let mut buffer = Buffer::new(&mut font_system, Metrics::new(20.0, 28.0));
        buffer.set_text(fits, &attrs, Shaping::Advanced, None);
        buffer.set_size(None, None);
        buffer.shape_until_scroll(&mut font_system, false);
        let room = buffer.layout_runs().next().expect("one line").line_w + padding * 20.0 + 1.0;
        let code = if padding > 0.0 {
            attrs.clone().inline_padding(padding)
        } else {
            attrs.clone()
        };
        buffer.set_rich_text([(text, code)], &attrs, Shaping::Advanced, None);
        buffer.set_size(Some(room), None);
        buffer.shape_until_scroll(&mut font_system, false);
        buffer
            .layout_runs()
            .map(|run| {
                assert!(run.line_w <= room);
                let (first, last) = (run.glyphs.first().unwrap(), run.glyphs.last().unwrap());
                text[first.start..last.end].to_owned()
            })
            .collect::<Vec<_>>()
    };
    let name = "receipts_account_created_idx";
    assert_eq!(
        lines(name, 0.25, "receipts_account_created_i"),
        ["receipts_account_created_", "idx"]
    );
    assert_eq!(
        lines(name, 0.25, "receipts_acc"),
        ["receipts_", "account_", "created_idx"]
    );
    assert_eq!(
        lines("ledger::receipts::Index", 0.25, "ledger::receipts::I"),
        ["ledger::receipts::", "Index"]
    );
    // Without a separator on the line it is broken where the line ends, and
    // text that isn't code always is.
    assert_eq!(lines("receipts_idx", 0.25, "rece")[0], "rece");
    assert_eq!(
        lines(name, 0.0, "receipts_account_created_i")[0],
        "receipts_account_created_i"
    );
}

/// Lays out `before`, a box over `boxed` `width` EM wide, and `after` at 20px
/// in `wrap_width`, returning each glyph's line, metadata, start, x and width.
fn boxed_layout(
    font_system: &mut FontSystem,
    before: &str,
    boxed: &str,
    after: &str,
    width: f32,
    wrap_width: f32,
) -> (Buffer, Vec<(usize, usize, usize, f32, f32)>) {
    let mut buffer = Buffer::new(font_system, Metrics::new(20.0, 28.0));
    let attrs = Attrs::new();
    buffer.set_rich_text(
        [
            (before, attrs.clone().metadata(0)),
            (boxed, attrs.clone().metadata(1).inline_box(width)),
            (after, attrs.clone().metadata(2)),
        ],
        &attrs,
        Shaping::Advanced,
        None,
    );
    buffer.set_size(Some(wrap_width), None);
    buffer.shape_until_scroll(font_system, false);
    let glyphs = buffer
        .layout_runs()
        .enumerate()
        .flat_map(|(line, run)| {
            run.glyphs
                .iter()
                .map(move |glyph| (line, glyph.metadata, glyph.start, glyph.x, glyph.w))
                .collect::<Vec<_>>()
        })
        .collect();
    (buffer, glyphs)
}

// An inline box is laid out exactly its width wide, all of it in its first
// glyph's box, and keeps every glyph's metadata and source range (cagents#6610).
#[test]
fn inline_box_lays_out_exactly_its_width_in_its_first_glyph() {
    let mut font_system = FontSystem::new();
    let (_, glyphs) = boxed_layout(&mut font_system, "a ", r"\frac{a}{b}", ". b", 3.0, 1000.0);
    let boxed = glyphs
        .iter()
        .filter(|glyph| glyph.1 == 1)
        .collect::<Vec<_>>();
    // Every source byte keeps a glyph, in order, carrying the span's metadata.
    assert_eq!(
        boxed.iter().map(|glyph| glyph.2).collect::<Vec<_>>(),
        (2..2 + r"\frac{a}{b}".len()).collect::<Vec<_>>()
    );
    let first = boxed[0];
    assert!((first.4 - 60.0).abs() < 0.01, "{first:?}");
    for glyph in &boxed[1..] {
        assert_eq!(glyph.4, 0.0);
        assert!((glyph.3 - (first.3 + 60.0)).abs() < 0.01);
    }
    // The text after the box starts where the room ends.
    let after = glyphs.iter().find(|glyph| glyph.1 == 2).unwrap();
    assert!((after.3 - (first.3 + 60.0)).abs() < 0.01);
    // The text before it is where it is without the box.
    let before = glyphs.iter().rfind(|glyph| glyph.1 == 0).unwrap();
    assert!((before.3 + before.4 - first.3).abs() < 0.01);
}

// A box's spaces are neither break opportunities nor hanging blanks: it wraps
// as one unit, never inside.
#[test]
fn inline_box_wraps_as_a_unit_and_never_inside() {
    let mut font_system = FontSystem::new();
    let boxed = "x + y = z ";
    // Room on the first line for the text before but not for the box.
    let (_, glyphs) = boxed_layout(&mut font_system, "word ", boxed, " tail", 6.0, 100.0);
    let lines = glyphs
        .iter()
        .filter(|glyph| glyph.1 == 1)
        .map(|glyph| glyph.0)
        .collect::<Vec<_>>();
    assert_eq!(lines.len(), boxed.len());
    assert!(lines.iter().all(|line| *line == 1), "{glyphs:?}");
    let first = glyphs.iter().find(|glyph| glyph.1 == 1).unwrap();
    assert_eq!(first.3, 0.0);
    // A box wider than the line still stays whole, on a line of its own.
    let (_, glyphs) = boxed_layout(&mut font_system, "word ", boxed, " tail", 20.0, 100.0);
    let lines = glyphs
        .iter()
        .filter(|glyph| glyph.1 == 1)
        .map(|glyph| glyph.0)
        .collect::<Vec<_>>();
    assert!(
        lines.windows(2).all(|pair| pair[0] == pair[1]),
        "{glyphs:?}"
    );
}

// A hit in the box's left half lands before it, one in its right half after
// its first character, as for any glyph.
#[test]
fn inline_box_hits_map_into_its_source() {
    let mut font_system = FontSystem::new();
    let (buffer, glyphs) = boxed_layout(&mut font_system, "a ", "xyz", " b", 4.0, 1000.0);
    let first = glyphs.iter().find(|glyph| glyph.1 == 1).unwrap();
    let left = buffer.hit(first.3 + 10.0, 10.0).expect("hit");
    assert_eq!(left.index, 2);
    let right = buffer.hit(first.3 + 70.0, 10.0).expect("hit");
    assert_eq!(right.index, 3);
}

// In a right-to-left paragraph the box keeps its width in its first glyph's
// box and its glyphs' source ranges.
#[test]
fn inline_box_keeps_its_room_in_a_right_to_left_paragraph() {
    let mut font_system = FontSystem::new();
    let (_, glyphs) = boxed_layout(&mut font_system, "שלום ", "x^2", " עולם", 2.5, 1000.0);
    let boxed = glyphs
        .iter()
        .filter(|glyph| glyph.1 == 1)
        .collect::<Vec<_>>();
    assert_eq!(boxed.len(), 3);
    let wide = boxed
        .iter()
        .filter(|glyph| glyph.4 > 0.0)
        .collect::<Vec<_>>();
    assert_eq!(wide.len(), 1);
    assert_eq!(wide[0].2, "שלום ".len());
    assert!((wide[0].4 - 50.0).abs() < 0.01);
    let mut starts = boxed.iter().map(|glyph| glyph.2).collect::<Vec<_>>();
    starts.sort_unstable();
    let start = "שלום ".len();
    assert_eq!(starts, vec![start, start + 1, start + 2]);
}

// The offset of a line in rich text is what the lines before it and their
// endings add up to, whatever character ended each paragraph.
#[test]
fn rich_text_lines_and_endings_add_up_to_the_text() {
    let mut font_system = FontSystem::new();
    let mut buffer = Buffer::new(&mut font_system, Metrics::new(20.0, 25.0));
    for (text, expected) in [
        (
            "a\u{2029}日本\u{85}b\rc\nd\u{1c}e",
            &["a", "日本", "b", "c", "d", "e"][..],
        ),
        // Text that is all ASCII is split another way.
        ("a\r\n\r\nb\nc", &["a", "", "b", "c"][..]),
    ] {
        buffer.set_rich_text(
            [(text, Attrs::new())],
            &Attrs::new(),
            Shaping::Advanced,
            None,
        );
        let mut start = 0;
        let mut lines = Vec::new();
        for line in &buffer.lines {
            lines.push(line.text());
            assert_eq!(
                text.get(start..start + line.text().len()),
                Some(line.text())
            );
            start += line.text().len() + line.ending().as_str().len();
        }
        assert_eq!(lines, expected);
    }
}

// Plain text ends a line only at CR and LF, so one line can hold paragraphs
// that run opposite ways. It is laid out in the direction of the first.
#[test]
fn paragraphs_of_both_directions_share_a_line() {
    let mut font_system = FontSystem::new();
    let mut buffer = Buffer::new(&mut font_system, Metrics::new(20.0, 25.0));
    for (text, rtl) in [
        ("left\u{2029}שלום\u{85}left", false),
        ("שלום\u{2029}left", true),
    ] {
        buffer.set_text(text, &Attrs::new(), Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut font_system, false);
        let runs: Vec<_> = buffer.layout_runs().map(|run| run.rtl).collect();
        assert_eq!(runs, [rtl], "{text:?}");
    }
}

/// What one line needed to be laid out is kept for the next, and a long line
/// needs a lot.
#[test]
fn a_very_long_line_leaves_the_next_as_it_would_be() {
    let mut font_system = FontSystem::new();
    let mut lay = |text: &str| {
        let mut buffer = Buffer::new(&mut font_system, Metrics::new(14.0, 20.0));
        let mut buffer = buffer.borrow_with(&mut font_system);
        buffer.set_text(text, &Attrs::new(), Shaping::Advanced, None);
        buffer.set_size(Some(200.0), None);
        buffer
            .layout_runs()
            .map(|run| {
                let glyphs = run.glyphs.iter();
                glyphs
                    .map(|glyph| (glyph.start, glyph.glyph_id, glyph.x))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
    };

    let text = "A paragraph that takes a few lines of the width it is given here.";
    let before = lay(text);
    assert!(before.len() > 1, "{} lines", before.len());
    let long = lay(&"words ".repeat(4_000));
    assert!(long.len() > 500, "{} lines", long.len());
    assert_eq!(lay(text), before);
}
