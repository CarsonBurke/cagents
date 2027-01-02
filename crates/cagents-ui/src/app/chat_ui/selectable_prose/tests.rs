use super::*;
use crate::text_selection::visit_range_bounds;
use unicode_segmentation::UnicodeSegmentation;

#[test]
fn selection_and_find_preserve_markdown_strikes_and_span_underlines() {
    use iced::advanced::renderer::{Headless, Renderer};

    let cached = CachedItem::new(
        &ItemContent::Text {
            text: "~~x       x~~".to_owned(),
            thinking: false,
            phase: chat::Phase::Final,
        },
        crate::settings::SyntaxTheme::Auto,
    );
    let markdown::Item::Paragraph(text) = &cached.markdown.items()[0] else {
        panic!("fixture must render as an ordinary Markdown paragraph");
    };
    let authored = text.spans(markdown::Style::from(iced::Theme::Light));
    assert!(authored.iter().all(|span| span.strikethrough));
    for underline in [false, true] {
        // Integer decoration positions isolate an opaque foreground pixel
        // inside whitespace, where text glyphs cannot hide a lost stroke.
        let (size, line_height, stroke_y) = if underline {
            (25.0_f32, 31.0_f32, 26)
        } else {
            (20.0_f32, 24.0_f32, 12)
        };
        for mode in 0..3 {
            let mut renderer = crate::app::tests::headless_renderer();
            let spans: Arc<[_]> = authored
                .iter()
                .cloned()
                .map(|mut span| {
                    span.color = Some(iced::Color::BLACK);
                    span.underline = underline;
                    span.strikethrough = !underline;
                    span.line_height =
                        Some(iced::widget::text::LineHeight::Absolute(line_height.into()));
                    span
                })
                .collect::<Vec<_>>()
                .into();
            let plain: Arc<str> = spans
                .iter()
                .map(|span| span.text.as_ref())
                .collect::<String>()
                .into();
            let mut selectable = Selectable {
                inlines: None,
                display_room: None,
                find_enabled: true,
                plain: plain.clone(),
                spans,
                matches: vec![].into(),
                size: size.into(),
                font: iced::Font::default(),
                target: Target {
                    card: CardId::new(),
                    generation: 0,
                },
                logical: None,
                flow: None,
                _flow_ready: None,
            };
            let mut tree =
                Tree::new(&selectable as &dyn Widget<Message, cosmic::Theme, cosmic::Renderer>);
            let node = selectable.layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(400.0, 100.0)),
            );
            let state = tree.state.downcast_mut::<State>();
            let x = state
                .paragraph()
                .buffer()
                .layout_runs()
                .find_map(|run| {
                    run.glyphs
                        .iter()
                        .find(|glyph| run.text[glyph.start..glyph.end].trim().is_empty())
                        .map(|glyph| (glyph.x + glyph.w * 0.5) as usize)
                })
                .expect("fixture must contain a shaped whitespace region");
            match mode {
                1 => {
                    state.anchor = 0;
                    state.end = plain.len();
                }
                2 => selectable.matches = vec![0..plain.len()].into(),
                _ => {}
            }
            let viewport = Rectangle::with_size(Size::new(400.0, 100.0));
            renderer.reset(viewport);
            selectable.draw(
                &tree,
                &mut renderer,
                &cosmic::theme::active(),
                &renderer::Style::default(),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &viewport,
            );
            let pixels = renderer.screenshot(Size::new(400, 100), 1.0, iced::Color::WHITE);
            assert_eq!(
                &pixels[(stroke_y * 400 + x) * 4..][..4],
                &[0, 0, 0, 255],
                "decoration disappears over highlight: underline={underline}, mode={mode}"
            );
        }
    }
}

#[test]
fn selection_paints_every_selected_glyph_across_bidirectional_visual_runs() {
    assert_bidirectional_paint(false);
}

#[test]
fn find_paints_every_matching_glyph_across_bidirectional_visual_runs() {
    assert_bidirectional_paint(true);
}

#[test]
fn selection_and_find_paint_only_the_hit_testable_part_of_a_ligature() {
    use iced::advanced::renderer::{Headless, Renderer};

    for (source, expected, rtl) in [("office affinity", "f", false), ("لا", "ل", true)] {
        for find in [false, true] {
            let mut renderer = crate::app::tests::headless_renderer();
            let mut selectable = Selectable {
                inlines: None,
                display_room: None,
                find_enabled: true,
                plain: source.into(),
                spans: vec![Span::new(source)].into(),
                matches: vec![].into(),
                size: 32.0.into(),
                font: iced::Font::with_name("DejaVu Sans"),
                target: Target {
                    card: CardId::new(),
                    generation: 0,
                },
                logical: None,
                flow: None,
                _flow_ready: None,
            };
            let mut tree =
                Tree::new(&selectable as &dyn Widget<Message, cosmic::Theme, cosmic::Renderer>);
            let limits = layout::Limits::new(Size::ZERO, Size::new(400.0, 100.0));
            let node = selectable.layout(&mut tree, &renderer, &limits);
            let state = tree.state.downcast_mut::<State>();
            let (start, end, x, y, width, count) = state
                .paragraph()
                .buffer()
                .layout_runs()
                .find_map(|run| {
                    run.glyphs.iter().find_map(|glyph| {
                        let cluster = &run.text[glyph.start..glyph.end];
                        let count = cluster.graphemes(true).count();
                        (count > 1).then(|| {
                            (
                                glyph.start,
                                glyph.start + cluster.graphemes(true).next().unwrap().len(),
                                glyph.x,
                                run.line_top,
                                glyph.w / count as f32,
                                count,
                            )
                        })
                    })
                })
                .expect("fixture font must shape a real multi-grapheme ligature");
            assert_eq!(
                state.hit(Point::new(
                    x + width * if rtl { 0.25 } else { 0.75 },
                    y + 1.0
                )),
                end,
                "the first ligature component must expose its own caret endpoint"
            );
            assert_eq!(&source[start..end], expected);
            if find {
                selectable.matches = vec![start..end].into();
            } else {
                state.anchor = start;
                state.end = end;
            }
            let viewport = Rectangle::with_size(Size::new(400.0, 100.0));
            renderer.reset(viewport);
            selectable.draw(
                &tree,
                &mut renderer,
                &cosmic::theme::active(),
                &renderer::Style::default(),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &viewport,
            );
            let pixels = renderer.screenshot(Size::new(400, 100), 1.0, iced::Color::WHITE);
            let color = if find {
                design::find_match_wash(&cosmic::theme::active())
            } else {
                design::selection_wash(&cosmic::theme::active())
            }
            .into_rgba8();
            for part in 0..count {
                let px = (x + width * (part as f32 + 0.5)) as usize;
                let py = (y + 1.0) as usize;
                let painted = pixels[(py * 400 + px) * 4..][..4]
                    .iter()
                    .zip(color)
                    .all(|(actual, expected)| actual.abs_diff(expected) <= 1);
                assert_eq!(painted, part == 0, "ligature component {part}, find={find}");
            }
        }
    }
}

fn assert_bidirectional_paint(find: bool) {
    use iced::advanced::renderer::{Headless, Renderer};

    let mut renderer = crate::app::tests::headless_renderer();
    let source = "hello שלום world";
    let mut selectable = Selectable {
        inlines: None,
        display_room: None,
        find_enabled: true,
        plain: source.into(),
        spans: vec![Span::new(source)].into(),
        matches: vec![].into(),
        size: design::TEXT_TRANSCRIPT.into(),
        font: iced::Font::default(),
        target: Target {
            card: CardId::new(),
            generation: 0,
        },
        logical: None,
        flow: None,
        _flow_ready: None,
    };
    let mut tree = Tree::new(&selectable as &dyn Widget<Message, cosmic::Theme, cosmic::Renderer>);
    let limits = layout::Limits::new(Size::ZERO, Size::new(400.0, 100.0));
    selectable.layout(&mut tree, &renderer, &limits);
    // A logical selection cuts the RTL word and continues into LTR text.
    // Its selected glyphs are separated by an unselected visual glyph.
    let start = "hello ש".len();
    let state = tree.state.downcast_mut::<State>();
    if find {
        selectable.matches = vec![start..source.len()].into();
    } else {
        state.anchor = start;
        state.end = source.len();
    }
    let node = selectable.layout(&mut tree, &renderer, &limits);
    let state = tree.state.downcast_ref::<State>();
    let probes: Vec<_> = state
        .paragraph()
        .buffer()
        .layout_runs()
        .flat_map(|run| {
            run.glyphs.iter().map(move |glyph| {
                (
                    glyph.start,
                    (glyph.x + glyph.w * 0.5) as usize,
                    (run.line_top + 1.0) as usize,
                )
            })
        })
        .collect();
    let viewport = Rectangle::with_size(Size::new(400.0, 100.0));
    renderer.reset(viewport);
    selectable.draw(
        &tree,
        &mut renderer,
        &cosmic::theme::active(),
        &renderer::Style::default(),
        Layout::new(&node),
        mouse::Cursor::Unavailable,
        &viewport,
    );
    let pixels = renderer.screenshot(Size::new(400, 100), 1.0, iced::Color::WHITE);
    let selected = if find {
        design::find_match_wash(&cosmic::theme::active())
    } else {
        design::selection_wash(&cosmic::theme::active())
    }
    .into_rgba8();
    for (byte, x, y) in probes {
        let pixel = &pixels[(y * 400 + x) * 4..][..4];
        let painted = pixel
            .iter()
            .zip(selected)
            .all(|(actual, expected)| actual.abs_diff(expected) <= 1);
        assert_eq!(
            painted,
            byte >= start,
            "selection paint disagrees at source byte {byte}, pixel ({x}, {y}): {pixel:?}"
        );
    }
}

#[test]
fn prose_exposes_full_text_and_stable_accessible_identity() {
    let mut element = text(
        vec![Span::new("α first\nβ second")].into(),
        design::TEXT_TRANSCRIPT.into(),
        iced::Font::default(),
        Target {
            card: CardId::new(),
            generation: 0,
        },
        None,
    );
    let mut tree = Tree::new(&element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &crate::app::tests::headless_renderer(),
        &layout::Limits::new(Size::ZERO, Size::new(80.0, 40.0)),
    );
    assert!(node.size().width > 0.0 && node.size().width <= 80.0);
    assert!(node.size().height > 0.0 && node.size().height <= 40.0);
    let scrolled = Layout::with_offset(iced::Vector::new(12.0, 50.0), &node)
        .with_virtual_offset(iced::Vector::new(0.0, 37.0));
    let first = element
        .as_widget()
        .a11y_nodes(scrolled, &tree, mouse::Cursor::Unavailable);
    let second = element
        .as_widget()
        .a11y_nodes(scrolled, &tree, mouse::Cursor::Unavailable);
    assert_eq!(first.root()[0].id(), second.root()[0].id());
    let bounds = first.root()[0].node().bounds().unwrap();
    assert_eq!(
        (bounds.x0, bounds.y0, bounds.x1, bounds.y1),
        (
            12.0,
            13.0,
            12.0 + node.size().width as f64,
            13.0 + node.size().height as f64
        )
    );
    assert_eq!(first.root()[0].node().value(), Some("α first\nβ second"));
    assert_eq!(
        first.root()[0].node().role(),
        iced_accessibility::accesskit::Role::Label
    );
}

#[test]
fn shaped_hit_testing_keeps_multiline_offsets_and_outside_drag_direction() {
    let spans: Arc<[Span<'static, markdown::Uri>]> = vec![Span::new("α first\nβ second")].into();
    let selectable = Selectable {
        inlines: None,
        display_room: None,
        find_enabled: true,
        logical: None,
        flow: None,
        _flow_ready: None,
        plain: "α first\nβ second".into(),
        spans: spans.clone(),
        matches: vec![].into(),
        size: design::TEXT_TRANSCRIPT.into(),
        font: iced::Font::default(),
        target: Target {
            card: CardId::new(),
            generation: 0,
        },
    };
    let state = State {
        plain: selectable.plain.clone(),
        spans: Some(spans),
        shape: Some(Shape {
            bounds: Size::new(300.0, 200.0),
            size: selectable.size,
            font: selectable.font,
            shaping: iced::widget::text::Shaping::Advanced,
        }),
        ..Default::default()
    };
    let second = state
        .paragraph()
        .buffer()
        .layout_runs()
        .find(|run| run.line_i == 1)
        .unwrap();
    assert_eq!(
        selectable.hit(&state, Point::new(-20.0, second.line_top + 2.0)),
        "α first\n".len()
    );
    assert_eq!(selectable.hit(&state, Point::new(80.0, -20.0)), 0);
    assert_eq!(
        selectable.hit(&state, Point::new(0.0, 400.0)),
        selectable.plain.len()
    );
}

#[test]
fn direct_paint_and_logical_navigation_use_bounded_unicode_glyph_geometry() {
    let renderer = crate::app::tests::headless_renderer();
    let source = "Latin fi e\u{301} αβ العربية text";
    let identity = 0x1234;
    let mut element = logical_text(
        vec![Span::new(source.to_owned())].into(),
        design::TEXT_TRANSCRIPT.into(),
        iced::Font::default(),
        Target {
            card: CardId::new(),
            generation: 0,
        },
        None,
        Logical::new(identity, 100),
    );
    let mut tree = Tree::new(&element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(150.0, f32::INFINITY)),
    );
    let state = tree.state.downcast_ref::<State>();
    for (byte, ch) in source.char_indices().filter(|(_, ch)| !ch.is_whitespace()) {
        let mut painted = Vec::new();
        visit_range_bounds(state.paragraph(), &[byte..byte + ch.len_utf8()], |bounds| {
            painted.push(bounds)
        });
        assert!(
            !painted.is_empty(),
            "every selected grapheme paints its existing cluster"
        );
        for bounds in painted {
            assert!(bounds.x >= -0.5 && bounds.x + bounds.width <= 150.5);
            assert!(bounds.y >= -0.5 && bounds.y + bounds.height <= node.size().height + 0.5);
        }
        assert!(state.logical_byte_bounds(identity, 100 + byte).is_some());
    }
    assert!(state.logical_byte_bounds(identity, 99).is_none());
    assert!(state.logical_byte_bounds(identity + 1, 100).is_none());
    assert_eq!(
        state.paragraph_builds.get(),
        1,
        "paint/navigation reuse the same paragraph"
    );
}

#[test]
fn a_republished_paragraph_keeps_its_shape_until_its_spans_change() {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let linked = |color: Option<iced::Color>, link: &str| -> Arc<[Span<'static, markdown::Uri>]> {
        vec![
            Span::new("A settled paragraph of a streaming answer. ".repeat(8)).color_maybe(color),
            Span::new("linked").link(markdown::Uri::from(link)),
        ]
        .into()
    };
    let spans = |color: Option<iced::Color>| linked(color, "source.rs");
    let limits = layout::Limits::new(Size::ZERO, Size::new(400.0, f32::INFINITY));
    let mut element = text(
        spans(None),
        design::TEXT_TRANSCRIPT.into(),
        iced::Font::default(),
        target,
        None,
    );
    let mut tree = Tree::new(&element);
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert_eq!(tree.state.downcast_ref::<State>().paragraph_builds.get(), 1);

    // The next publication parses the same block into a new allocation.
    let republished = spans(None);
    let mut element = text(
        republished.clone(),
        design::TEXT_TRANSCRIPT.into(),
        iced::Font::default(),
        target,
        None,
    );
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let state = tree.state.downcast_ref::<State>();
    assert_eq!(
        state.paragraph_builds.get(),
        1,
        "equal spans keep the shaped paragraph"
    );
    assert!(
        state
            .spans
            .as_ref()
            .is_some_and(|spans| Arc::ptr_eq(spans, &republished)),
        "links and highlights are read from the spans now drawn"
    );
    let wide = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits)
        .size();

    // A link is not shaped: a new destination keeps the paragraph, and
    // the link read from the spans is the new one.
    let mut element = text(
        linked(None, "moved.rs"),
        design::TEXT_TRANSCRIPT.into(),
        iced::Font::default(),
        target,
        None,
    );
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let state = tree.state.downcast_ref::<State>();
    assert_eq!(
        state.paragraph_builds.get(),
        1,
        "a new link keeps the shape"
    );
    assert_eq!(
        state
            .spans
            .as_ref()
            .and_then(|spans| spans[1].link.as_ref())
            .map(|link| &**link),
        Some("moved.rs")
    );

    // A kept paragraph still follows the width it is laid out at.
    let mut element = text(
        spans(None),
        design::TEXT_TRANSCRIPT.into(),
        iced::Font::default(),
        target,
        None,
    );
    let narrow = element
        .as_widget_mut()
        .layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(200.0, f32::INFINITY)),
        )
        .size();
    assert_eq!(
        tree.state.downcast_ref::<State>().paragraph_builds.get(),
        1,
        "a narrower width rewraps the kept paragraph without shaping it again"
    );
    assert!(
        narrow.height > wide.height && narrow.width <= 200.0,
        "the kept paragraph wraps to the narrower width: {wide:?} then {narrow:?}"
    );

    let mut element = text(
        spans(Some(iced::Color::from_rgb(1.0, 0.0, 0.0))),
        design::TEXT_TRANSCRIPT.into(),
        iced::Font::default(),
        target,
        None,
    );
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert_eq!(
        tree.state.downcast_ref::<State>().paragraph_builds.get(),
        2,
        "a span that shapes differently is shaped again"
    );
}

#[test]
fn selection_reuses_the_paragraph_used_for_drawing_and_hit_testing() {
    let renderer = crate::app::tests::headless_renderer();
    let mut element = text(
        vec![Span::new("linked α prose ".repeat(100)).link(markdown::Uri::from("source.rs"))]
            .into(),
        design::TEXT_TRANSCRIPT.into(),
        iced::Font::default(),
        Target {
            card: CardId::new(),
            generation: 0,
        },
        Some("prose"),
    );
    let mut tree = Tree::new(&element);
    let limits = layout::Limits::new(Size::ZERO, Size::new(400.0, f32::INFINITY));
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let state = tree.state.downcast_ref::<State>();
    let buffer = state.paragraph().buffer() as *const _ as usize;
    assert_eq!(state.paragraph_builds.get(), 1);
    assert!(
        tree.children.is_empty(),
        "no second rich-text paragraph tree"
    );
    for end in [1, 20, 100, 300] {
        let state = tree.state.downcast_mut::<State>();
        state.anchor = 0;
        state.end = end;
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let state = tree.state.downcast_ref::<State>();
        assert_eq!(
            state.paragraph_builds.get(),
            1,
            "selection does not construct another paragraph"
        );
        assert_eq!(
            buffer,
            state.paragraph().buffer() as *const _ as usize,
            "selection changes paint bounds instead of reshaping spans"
        );
    }
}

#[test]
fn long_tokens_wrap_with_accessible_glyphs_and_matching_hit_geometry() {
    let renderer = crate::app::tests::headless_renderer();
    let source = "w".repeat(3000);
    let spans: Arc<[Span<'static, markdown::Uri>]> =
        vec![Span::new(source.clone()).link(markdown::Uri::from("https://example.com"))].into();
    let mut selectable = Selectable {
        inlines: None,
        display_room: None,
        find_enabled: true,
        plain: source.clone().into(),
        spans,
        matches: vec![].into(),
        size: design::TEXT_TRANSCRIPT.into(),
        font: iced::Font::default(),
        target: Target {
            card: CardId::new(),
            generation: 0,
        },
        logical: None,
        flow: None,
        _flow_ready: None,
    };
    let mut tree = Tree::new(&selectable as &dyn Widget<Message, cosmic::Theme, cosmic::Renderer>);
    let node = selectable.layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(240.0, f32::INFINITY)),
    );
    let state = tree.state.downcast_ref::<State>();
    let runs: Vec<_> = state.paragraph().buffer().layout_runs().collect();
    assert!(
        runs.len() > 20,
        "a long token must wrap to many visible lines"
    );
    for run in &runs {
        for glyph in run.glyphs {
            assert!(
                glyph.x >= -0.01 && glyph.x + glyph.w <= 240.01,
                "a token glyph is outside the reading column"
            );
        }
    }
    let last = runs.last().unwrap();
    let last_glyph = last.glyphs.last().unwrap();
    let position = Point::new(last_glyph.x + last_glyph.w * 0.5, last.line_top + 2.0);
    assert!(
        state.hit(position) > source.len() - 32,
        "the tail remains hit-testable"
    );
    for fraction in [0.25, 0.75] {
        let point = Point::new(last_glyph.x + last_glyph.w * fraction, position.y);
        assert_eq!(state.link(point).as_deref(), Some("https://example.com"));
    }
    assert_eq!(
        state.link(Point::new(last_glyph.x + last_glyph.w + 2.0, position.y)),
        None
    );
    assert!(
        (node.size().height - state.paragraph().min_bounds().height).abs() < 0.1,
        "draw and hit-test paragraphs must have the same wrapped height"
    );
    assert_eq!(state.plain.as_ref(), source);
}

#[test]
fn hover_anchor_spans_full_link_and_line_so_card_never_overlaps_hovered_line() {
    let renderer = crate::app::tests::headless_renderer();
    let url = markdown::Uri::from("https://github.com/acme/widgets/pull/17539");
    let spans: Arc<[Span<'static, markdown::Uri>]> = vec![
        Span::new("See "),
        Span::new("\u{2007}\u{2007}").link(url.clone()),
        Span::new("#17539").link(url),
        Span::new(", the job that lists accounts."),
    ]
    .into();
    let plain = "See \u{2007}\u{2007}#17539, the job that lists accounts.";
    let mut selectable = Selectable {
        inlines: None,
        display_room: None,
        find_enabled: false,
        plain: plain.into(),
        spans,
        matches: vec![].into(),
        size: design::TEXT_TRANSCRIPT.into(),
        font: iced::Font::default(),
        target: Target {
            card: CardId::new(),
            generation: 0,
        },
        logical: None,
        flow: None,
        _flow_ready: None,
    };
    let mut tree = Tree::new(&selectable as &dyn Widget<Message, cosmic::Theme, cosmic::Renderer>);
    selectable.layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(400.0, f32::INFINITY)),
    );
    let state = tree.state.downcast_ref::<State>();
    let run = state.paragraph().buffer().layout_runs().next().unwrap();
    let glyph_span_glyph = run.glyphs.iter().find(|g| g.metadata == 1).unwrap();
    let label_span_glyph = run.glyphs.iter().find(|g| g.metadata == 2).unwrap();

    let anchor_from_glyph = state.anchor(
        1..3,
        Point::new(glyph_span_glyph.x + 1.0, run.line_top + 2.0),
        run.line_height,
    );
    let anchor_from_label = state.anchor(
        1..3,
        Point::new(label_span_glyph.x + 1.0, run.line_top + 2.0),
        run.line_height,
    );
    assert_eq!(
        anchor_from_glyph, anchor_from_label,
        "anchor stays stable across glyph and label spans"
    );
    assert_eq!(anchor_from_glyph.y, run.line_top);
    assert_eq!(anchor_from_glyph.height, run.line_height);

    let window_anchor = Rectangle::new(
        Point::new(anchor_from_label.x + 80.0, anchor_from_label.y + 320.0),
        anchor_from_label.size(),
    );
    let card = Size::new(380.0, 180.0);
    let placed =
        crate::interaction::place_for_anchor(window_anchor, card, Size::new(1200.0, 800.0));
    let card_rect = Rectangle::new(placed, card);
    assert!(
        card_rect.intersection(&window_anchor).is_none(),
        "hover card must not overlap the hovered line: card={card_rect:?} anchor={window_anchor:?}"
    );
    assert!(card_rect.y + card_rect.height <= window_anchor.y);
}

#[test]
fn a_selection_dragged_from_other_text_opens_no_pull_request_card() {
    let renderer = crate::app::tests::headless_renderer();
    let content = markdown::Content::parse_labelled(
        "See https://github.com/acme/widgets/pull/20",
        Arc::new(pull_request_links::fixture::fixture()),
    );
    let markdown::Item::Paragraph(text) = &content.items()[0] else {
        panic!("a paragraph");
    };
    let inlines = text.inlines().expect("a labelled reference");
    let linked = inlines.tips[0].0.clone();
    let mut selectable = Selectable {
        inlines: Some(inlines),
        display_room: None,
        find_enabled: false,
        plain: text.plain(),
        spans: text.spans(markdown::Style::from(iced::Theme::Light)),
        matches: vec![].into(),
        size: design::TEXT_TRANSCRIPT.into(),
        font: iced::Font::default(),
        target: Target {
            card: CardId::new(),
            generation: 0,
        },
        logical: None,
        flow: None,
        _flow_ready: None,
    };
    let mut tree = Tree::new(&selectable as &dyn Widget<Message, cosmic::Theme, cosmic::Renderer>);
    let viewport = Rectangle::with_size(Size::new(800.0, 400.0));
    let node = selectable.layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(800.0, f32::INFINITY)),
    );
    let on_link = tree
        .state
        .downcast_ref::<State>()
        .paragraph()
        .buffer()
        .layout_runs()
        .find_map(|run| {
            run.glyphs
                .iter()
                .find(|glyph| linked.contains(&glyph.metadata))
                .map(|glyph| {
                    Point::new(
                        glyph.x + glyph.w * 0.5,
                        run.line_top + run.line_height * 0.5,
                    )
                })
        })
        .expect("the link is drawn");
    // Another paragraph, below this one.
    let elsewhere = Point::new(on_link.x, node.size().height + 40.0);
    let mut messages = Vec::new();
    let mut opens_card = |event: mouse::Event, pointer: Point| {
        selectable.update(
            &mut tree,
            &Event::Mouse(event),
            Layout::new(&node),
            mouse::Cursor::Available(pointer),
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        tree.state.downcast_ref::<State>().link.is_some()
    };
    let moved = mouse::Event::CursorMoved { position: on_link };
    let left = mouse::Button::Left;

    assert!(!opens_card(mouse::Event::ButtonPressed(left), elsewhere));
    assert!(
        !opens_card(moved, on_link),
        "a card would take the release that ends the selection"
    );
    assert!(!opens_card(mouse::Event::ButtonReleased(left), on_link));
    assert!(opens_card(moved, on_link), "the link's card opens again");
}

#[test]
fn link_hit_uses_glyph_metadata_across_wrapping_and_bidi_boundaries() {
    let spans: Arc<[Span<'static, markdown::Uri>]> = vec![
        Span::new("linked ".repeat(12)).link(markdown::Uri::from("first")),
        Span::new(" plain "),
        Span::new("שלום".to_owned()).link(markdown::Uri::from("rtl")),
    ]
    .into();
    let state = State {
        plain: spans
            .iter()
            .map(|span| span.text.as_ref())
            .collect::<String>()
            .into(),
        spans: Some(spans.clone()),
        shape: Some(Shape {
            bounds: Size::new(110.0, f32::INFINITY),
            size: design::TEXT_TRANSCRIPT.into(),
            font: iced::Font::default(),
            shaping: iced::widget::text::Shaping::Advanced,
        }),
        ..Default::default()
    };
    let mut checked = [false; 3];
    let mut bottom = 0.0_f32;
    for run in state.paragraph().buffer().layout_runs() {
        bottom = bottom.max(run.line_top + run.line_height);
        for glyph in run.glyphs {
            checked[glyph.metadata] = true;
            for fraction in [0.25, 0.75] {
                let point = Point::new(
                    glyph.x + glyph.w * fraction,
                    run.line_top + run.line_height * 0.5,
                );
                assert_eq!(state.link(point), spans[glyph.metadata].link);
            }
        }
        assert_eq!(state.link(Point::new(-2.0, run.line_top + 2.0)), None);
        assert_eq!(state.link(Point::new(112.0, run.line_top + 2.0)), None);
    }
    assert_eq!(checked, [true; 3]);
    assert_eq!(state.link(Point::new(10.0, bottom + 2.0)), None);
}

#[test]
fn a_streamed_shrink_invalidates_selection_before_keyboard_copy() {
    let mut state = State {
        anchor: 3,
        end: 40,
        dragging: true,
        ..Default::default()
    };
    state.validate_selection("new");
    assert_eq!((state.anchor, state.end, state.dragging), (0, 0, false));
}

#[test]
fn selection_preserves_links_fonts_and_unicode_across_span_boundaries() {
    let spans: Arc<[Span<'static, markdown::Uri>]> = vec![
        Span::new("before α").font(iced::Font::MONOSPACE),
        Span::new("β linked").link(markdown::Uri::from("src/app.rs:42")),
    ]
    .into();
    let selectable = Selectable {
        inlines: None,
        display_room: None,
        find_enabled: true,
        logical: None,
        flow: None,
        _flow_ready: None,
        plain: "before αβ linked".into(),
        spans,
        matches: vec![].into(),
        size: design::TEXT_TRANSCRIPT.into(),
        font: iced::Font::default(),
        target: Target {
            card: CardId::new(),
            generation: 0,
        },
    };
    let state = State {
        anchor: "before ".len(),
        end: "before αβ".len(),
        ..State::default()
    };
    let selected = selectable.selected_spans(&state);
    assert_eq!(
        selected
            .iter()
            .map(|span| span.text.as_ref())
            .collect::<String>(),
        selectable.plain.as_ref()
    );
    assert_eq!(
        selected
            .iter()
            .filter(|span| span.highlight.is_some())
            .map(|span| span.text.as_ref())
            .collect::<String>(),
        "αβ"
    );
    assert!(
        selected
            .iter()
            .any(|span| span.link.as_deref() == Some("src/app.rs:42"))
    );
    assert_eq!(selected[0].font, Some(iced::Font::MONOSPACE));
}

#[test]
fn unicode_find_highlights_original_text_across_syntax_spans() {
    let selectable = Selectable {
        inlines: None,
        display_room: None,
        find_enabled: true,
        logical: None,
        flow: None,
        _flow_ready: None,
        plain: "Straße CAFÉ".into(),
        spans: vec![Span::new("Stra"), Span::new("ße"), Span::new(" CAFÉ")].into(),
        matches: super::super::find::ranges("Straße CAFÉ", "STRASSE").into(),
        size: design::TEXT_TRANSCRIPT.into(),
        font: iced::Font::default(),
        target: Target {
            card: CardId::new(),
            generation: 0,
        },
    };
    assert_eq!(
        selectable
            .selected_spans(&State::default())
            .iter()
            .filter(|span| span.highlight.is_some())
            .map(|span| span.text.as_ref())
            .collect::<String>(),
        "Straße"
    );
}

#[test]
fn find_marks_only_the_matching_text() {
    let selectable = Selectable {
        inlines: None,
        display_room: None,
        find_enabled: true,
        logical: None,
        flow: None,
        _flow_ready: None,
        plain: "one needle two".into(),
        spans: vec![Span::new("one needle two")].into(),
        matches: vec![4..10].into(),
        size: design::TEXT_TRANSCRIPT.into(),
        font: iced::Font::default(),
        target: Target {
            card: CardId::new(),
            generation: 0,
        },
    };
    let spans = selectable.selected_spans(&State::default());
    assert_eq!(
        spans
            .iter()
            .filter(|span| span.highlight.is_some())
            .map(|span| span.text.as_ref())
            .collect::<String>(),
        "needle"
    );
}

fn shaped(spans: Arc<[Span<'static, markdown::Uri>]>, width: f32) -> State {
    State {
        plain: spans
            .iter()
            .map(|span| span.text.as_ref())
            .collect::<String>()
            .into(),
        spans: Some(spans),
        shape: Some(Shape {
            bounds: Size::new(width, f32::INFINITY),
            size: design::TEXT_TRANSCRIPT.into(),
            font: iced::Font::default(),
            shaping: iced::widget::text::Shaping::Advanced,
        }),
        ..Default::default()
    }
}

#[test]
fn inline_code_is_smaller_but_keeps_the_prose_line_pitch_and_baseline() {
    let spans = inline_code_answer_spans(&cosmic::Theme::dark());
    let size = design::TEXT_TRANSCRIPT;
    let pitch = iced::widget::text::LineHeight::default()
        .to_absolute(size.into())
        .0;
    let code = |index: usize| spans[index].highlight.is_some();
    // From one long line to a pane narrow enough that code fills lines.
    for width in [700.0, 260.0, 150.0] {
        let state = shaped(spans.clone(), width);
        let paragraph = state.paragraph();
        let mut shared_baseline = None;
        let (mut mixed, mut code_only, mut lines) = (0, 0, 0);
        for (line, run) in paragraph.buffer().layout_runs().enumerate() {
            lines += 1;
            assert_eq!(run.line_height, pitch, "line {line} at {width}");
            assert!(
                (run.line_top - line as f32 * pitch).abs() < 0.01,
                "line {line} at {width} starts off the prose pitch"
            );
            for glyph in run.glyphs {
                let expected = if code(glyph.metadata) {
                    size * design::INLINE_CODE_RELATIVE_SIZE
                } else {
                    size
                };
                assert_eq!(glyph.font_size, expected);
            }
            let coded = run
                .glyphs
                .iter()
                .filter(|glyph| code(glyph.metadata))
                .count();
            if coded == run.glyphs.len() {
                code_only += 1;
            } else if coded > 0 {
                mixed += 1;
            }
            // Prose lines, lines with code among the prose and lines of
            // nothing but the smaller code share one baseline.
            let baseline = run.line_y - run.line_top;
            let shared = *shared_baseline.get_or_insert(baseline);
            assert!(
                (baseline - shared).abs() < 0.01,
                "line {line} at {width}: baseline {baseline} against {shared}"
            );
        }
        // Each code span lays out room at both ends, inside its glyph
        // boxes, so the chip keeps clear of the letters beside it.
        let room = design::inline_code_inline_padding(size);
        for (index, span) in spans.iter().enumerate().filter(|(index, _)| code(*index)) {
            let glyphs = paragraph
                .buffer()
                .layout_runs()
                .flat_map(|run| run.glyphs.iter())
                .filter(|glyph| glyph.metadata == index)
                .collect::<Vec<_>>();
            let first = glyphs.first().expect("shaped code");
            assert!((first.x_offset * first.font_size - room).abs() < 0.01);
            // Monospace letters share one advance; the edges add the room.
            // A space the span wraps at is not laid out, so count glyphs.
            let advance = glyphs[1].w;
            let span_width = glyphs.iter().map(|glyph| glyph.w).sum::<f32>();
            let letters = glyphs.len() as f32;
            assert!(
                (span_width - (letters * advance + 2.0 * room)).abs() < 0.01,
                "{:?} at {width}",
                span.text
            );
        }
        assert!(mixed > 0, "{width} has lines with code beside prose");
        if width < 200.0 {
            assert!(code_only > 0, "{width} has lines of nothing but code");
        }
        assert!((paragraph.min_height() - lines as f32 * pitch).abs() < 0.01);
    }
}

#[test]
fn inline_code_chip_reaches_the_frame_inside_its_line_on_both_themes() {
    use iced::advanced::renderer::{Headless, Renderer};
    for theme in [cosmic::Theme::dark(), cosmic::Theme::light()] {
        let spans = inline_code_answer_spans(&theme);
        let base = design::base(&theme);
        let chip = design::code_chip(&theme);
        let distinct = |a: [u8; 4], b: [u8; 4]| {
            a.iter()
                .zip(b)
                .take(3)
                .map(|(a, b)| a.abs_diff(b))
                .max()
                .unwrap()
        };
        assert!(
            distinct(chip.into_rgba8(), base.into_rgba8()) >= 16,
            "the chip must be visible on the surface, dark={}",
            theme.theme_type.is_dark()
        );
        let mut renderer = crate::app::tests::headless_renderer();
        let mut selectable = Selectable {
            inlines: None,
            display_room: None,
            find_enabled: false,
            plain: spans
                .iter()
                .map(|span| span.text.as_ref())
                .collect::<String>()
                .into(),
            spans: spans.clone(),
            matches: vec![].into(),
            size: design::TEXT_TRANSCRIPT.into(),
            font: iced::Font::default(),
            target: Target {
                card: CardId::new(),
                generation: 0,
            },
            logical: None,
            flow: None,
            _flow_ready: None,
        };
        let mut tree =
            Tree::new(&selectable as &dyn Widget<Message, cosmic::Theme, cosmic::Renderer>);
        let (width, height) = (700_u32, 80_u32);
        let node = selectable.layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(width as f32, height as f32)),
        );
        // The second code span starts inside the first line, so the
        // chip's side is in the frame rather than left of it.
        let state = tree.state.downcast_ref::<State>();
        let (left, top, line_height) = state
            .paragraph()
            .buffer()
            .layout_runs()
            .find_map(|run| {
                run.glyphs
                    .iter()
                    .find(|glyph| glyph.metadata > 0 && spans[glyph.metadata].highlight.is_some())
                    .map(|glyph| (glyph.x, run.line_top, run.line_height))
            })
            .expect("a second code span");
        let viewport = Rectangle::with_size(Size::new(width as f32, height as f32));
        renderer.reset(viewport);
        selectable.draw(
            &tree,
            &mut renderer,
            &theme,
            &renderer::Style::default(),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &viewport,
        );
        let pixels = renderer.screenshot(Size::new(width, height), 1.0, base);
        let at = |x: f32, y: f32| -> [u8; 4] {
            let index = (y as usize * width as usize + x as usize) * 4;
            pixels[index..index + 4].try_into().unwrap()
        };
        // In the room before the first letter, halfway down: the chip.
        let x = left + design::inline_code_inline_padding(design::TEXT_TRANSCRIPT) / 2.0;
        assert!(
            distinct(at(x, top + line_height * 0.6), chip.into_rgba8()) <= 2,
            "the chip is painted beside its code"
        );
        // The space before the code stays the surface.
        assert!(
            distinct(at(left - 1.0, top + line_height * 0.6), base.into_rgba8()) <= 2,
            "the chip stays within its code's room"
        );
        // The top of the line box stays the surface, so the chip on
        // the line above never meets this one.
        assert!(
            distinct(at(x, top + 1.0), base.into_rgba8()) <= 2,
            "the chip is inset from the top of its line"
        );
    }
}
