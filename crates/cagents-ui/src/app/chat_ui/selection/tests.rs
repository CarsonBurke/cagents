use super::*;

/// A prose document's outline names each block as the selection catalog
/// does, so find and selection agree on a block in a composite row.
#[test]
fn shared_outline_matches_actual_catalog_paths_for_quote_list_table_image_and_code() {
    let source = "# Heading\n\n> before **bold**\n>\n> - one\n> - two\n\n| First | Second |\n| --- | --- |\n| cell one | cell two |\n\n![alt text](https://example.test/image \"literal title\")\n\n```text\nfirst\nsecond\n```\n\n![Before](/b.png)\n\n![After](/a.png \"Settings\")\n\n[Old](/c.png) | [New](/d.png)\n\nAs `/e.png` shows.\n";
    let document = prose_document::Document::snapshot(
        &markdown::Content::parse(source),
        preparation::retire_document,
    );
    let id: Arc<str> = Arc::from("opaque:item");
    let mut builder = Catalog::builder();
    builder.markdown(&id, &[0], document.items());
    let catalog = builder.finish();
    let expected = catalog.owned_search_blocks(&HashSet::from([id.to_string()]));
    let actual = document
        .logical_ranges(&id, &[0], &[], false)
        .iter()
        .map(|logical| (logical.identity, logical.bytes.end))
        .collect::<Vec<_>>();
    assert_eq!(
        actual,
        expected
            .iter()
            .map(|(_, identity, text)| (*identity, text.len()))
            .collect::<Vec<_>>()
    );
    let found: Vec<&str> = expected.iter().map(|(_, _, text)| &**text).collect();
    assert_eq!(
        found[found.len() - 5..],
        ["Before", "Settings", "Old", "New", "As /e.png shows."],
        "names drawn beneath pictures are text, once each"
    );
}

#[test]
fn terminal_caret_enclosure_allows_one_float_step_and_refuses_clipped_or_invalid_rows() {
    let clip = Rectangle::new(Point::ORIGIN, Size::new(600.0, 10920.0));
    let actual = Rectangle::new(Point::new(0.0, 10_901.801), Size::new(0.0, 18.199_999));
    assert_eq!(
        (actual.y + actual.height).to_bits(),
        clip.height.to_bits() + 1
    );
    assert!(enclosed_caret_row(actual, clip, Vector::ZERO));
    assert!(!enclosed_caret_row(
        actual,
        Rectangle {
            height: clip.height.next_down(),
            ..clip
        },
        Vector::ZERO
    ));
    let clip = Rectangle::new(Point::new(0.0, 10.0), Size::new(100.0, 5.0));
    let row = |top| Rectangle::new(Point::new(0.0, top), Size::new(0.0, 15.0 - top));
    assert!(enclosed_caret_row(
        row(clip.y.next_down()),
        clip,
        Vector::ZERO
    ));
    assert!(!enclosed_caret_row(
        row(clip.y.next_down().next_down()),
        clip,
        Vector::ZERO
    ));
    assert!(!enclosed_caret_row(row(9.0), clip, Vector::ZERO));
    assert!(!enclosed_caret_row(
        Rectangle {
            y: 15.0,
            height: 1.0,
            ..row(10.0)
        },
        clip,
        Vector::ZERO
    ));
    assert!(!enclosed_caret_row(
        Rectangle {
            y: 8.0,
            height: 1.0,
            ..row(10.0)
        },
        clip,
        Vector::ZERO
    ));
    for bad in [0.0, -1.0, f32::INFINITY, f32::NAN] {
        assert!(!enclosed_caret_row(
            Rectangle {
                height: bad,
                ..row(10.0)
            },
            clip,
            Vector::ZERO
        ));
        assert!(!enclosed_caret_row(
            row(10.0),
            Rectangle {
                height: bad,
                ..clip
            },
            Vector::ZERO
        ));
        assert!(!enclosed_caret_row(
            row(10.0),
            Rectangle { width: bad, ..clip },
            Vector::ZERO
        ));
    }
    for bad in [f32::NEG_INFINITY, f32::INFINITY, f32::NAN] {
        assert!(!enclosed_caret_row(row(10.0), clip, Vector::new(0.0, bad)));
        assert!(!enclosed_caret_row(row(10.0), clip, Vector::new(bad, 0.0)));
        assert!(!enclosed_caret_row(
            Rectangle {
                y: bad,
                ..row(10.0)
            },
            clip,
            Vector::ZERO
        ));
        assert!(!enclosed_caret_row(
            row(10.0),
            Rectangle { y: bad, ..clip },
            Vector::ZERO
        ));
    }
    // Exact failing CRLF native geometry: the actual current end offset
    // renders at12575 although max travel is12575.189. Strict enclosure
    // must remain false; only the current rendered-end witness may own it.
    let native = RenderedEnd {
        viewport: Rectangle::with_size(Size::new(400.0, 400.0)),
        content: Rectangle::with_size(Size::new(400.0, 12975.189)),
        offset: Vector::new(0.0, 12575.0),
    };
    let row = Rectangle::new(Point::new(0.0, 12955.59), Size::new(0.0, 19.6));
    let clip = native.viewport;
    assert!(!enclosed_caret_row(row, clip, native.offset));
    assert!(native.contains_caret(row, clip, native.offset));
    let tiny = RenderedEnd {
        viewport: Rectangle {
            height: 400.0_f32.next_down().next_down(),
            ..native.viewport
        },
        content: native.viewport,
        offset: Vector::ZERO,
    };
    let tiny_row = Rectangle::new(Point::new(0.0, 380.0), Size::new(0.0, 20.0));
    assert!(tiny.content.height - tiny.viewport.height > 0.0);
    assert_eq!((tiny.content.height - tiny.viewport.height).round(), 0.0);
    assert!(!enclosed_caret_row(tiny_row, tiny.viewport, Vector::ZERO));
    assert!(!tiny.contains_caret(tiny_row, tiny.viewport, Vector::ZERO));
    for trim in [1.0, 2.0, 40.0] {
        let offset = Vector::new(0.0, native.offset.y - trim);
        assert!(!RenderedEnd { offset, ..native }.contains_caret(row, clip, offset));
    }
    assert!(!native.contains_caret(
        row,
        Rectangle {
            height: 399.0,
            ..clip
        },
        native.offset,
    ));
    assert!(!native.contains_caret(
        Rectangle {
            y: row.y - 1.0,
            ..row
        },
        clip,
        native.offset,
    ));
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        for offset in [Vector::new(bad, native.offset.y), Vector::new(0.0, bad)] {
            assert!(!RenderedEnd { offset, ..native }.contains_caret(row, clip, offset));
        }
    }
}

#[test]
fn native_terminal_newline_drag_keeps_source_end_and_rejects_hidden_or_stale_rows() {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let identity = logical_identity("terminal-pointer", &[0]);
    let prefix = "head\n";
    #[derive(Default)]
    struct Rows(Vec<(Rectangle, usize, String, bool)>);
    impl Operation for Rows {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn custom(&mut self, _: Option<&Id>, bounds: Rectangle, state: &mut dyn Any) {
            if let Some(prose) = state.downcast_ref::<Prose>() {
                self.0.push((
                    bounds,
                    prose.logical.as_ref().unwrap().start,
                    prose.plain.to_string(),
                    prose.empty_line_caret(),
                ));
            }
        }
    }
    for ending in ["\n", "\r\n"] {
        let source = format!("{prefix}{ending}");
        let make = |inner_height: f32, outer_height: f32, current_source: &str| {
            let leaf = |text: &str, start| {
                selectable_prose::logical_text(
                    vec![iced::widget::text::Span::new(text.to_owned())].into(),
                    14.0.into(),
                    iced::Font::MONOSPACE,
                    target,
                    None,
                    selectable_prose::Logical::new(identity, start),
                )
            };
            let inner = widget::scrollable(widget::column::with_children(vec![
                leaf(prefix, 0),
                leaf(ending, prefix.len()),
            ]))
            .height(Length::Fixed(inner_height))
            .width(Length::Fill);
            let content = scroll::transcript(inner, target, None, vec![], true, vec![]);
            let mut catalog = Catalog::builder();
            catalog.plain("terminal-pointer", &[0], Arc::from(current_source));
            let element =
                transcript_catalogued(content, target, None, catalog.finish(), Default::default());
            (
                element,
                layout::Limits::new(Size::ZERO, Size::new(300.0, outer_height)),
            )
        };
        // Derive the real native row boundary from its actual laid-out
        // Tree, then use native scrollable heights to expose or clip it.
        let (mut calibration, limits) = make(100.0, 400.0, &source);
        let mut calibration_tree = Tree::new(&calibration);
        let calibration_node =
            calibration
                .as_widget_mut()
                .layout(&mut calibration_tree, &renderer, &limits);
        let mut rows = Rows::default();
        calibration.as_widget_mut().operate(
            &mut calibration_tree,
            Layout::new(&calibration_node),
            &renderer,
            &mut rows,
        );
        assert_eq!(rows.0.len(), 2);
        let first = rows.0[0].0;
        let last = rows.0[1].0;
        assert_eq!(
            (rows.0[1].1, rows.0[1].2.as_str(), rows.0[1].3),
            (prefix.len(), ending, true)
        );
        let bottom = last.y + last.height;
        let wrong_tail = format!("{prefix}{}", "X".repeat(ending.len()));
        let wrong_length = format!("{source}x");
        for (case, inner_height, outer_height, current_source, reaches_end) in [
            ("full inner row", bottom, 400.0, source.as_str(), true),
            (
                "outer viewport boundary",
                bottom,
                bottom,
                source.as_str(),
                true,
            ),
            (
                "one float step",
                bottom.next_down(),
                400.0,
                source.as_str(),
                true,
            ),
            (
                "two float steps clipped",
                bottom.next_down().next_down(),
                400.0,
                source.as_str(),
                false,
            ),
            (
                "partially clipped",
                bottom - last.height / 2.0,
                400.0,
                source.as_str(),
                false,
            ),
            ("fully hidden", last.y - 1.0, 400.0, source.as_str(), false),
            (
                "changed terminal bytes",
                bottom,
                400.0,
                wrong_tail.as_str(),
                false,
            ),
            (
                "changed source length",
                bottom,
                400.0,
                wrong_length.as_str(),
                false,
            ),
        ] {
            let (mut element, limits) = make(inner_height, outer_height, current_source);
            let mut tree = Tree::new(&element);
            let mut node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            let viewport = Rectangle::with_size(Size::new(300.0, outer_height));
            let start = Point::new(first.x, first.y + 3.0);
            let end = Point::new(last.x + 5.0, bottom + 1.0);
            let mut clipboard = ClipboardText::default();
            for (event, pointer) in [
                (
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                    start,
                ),
                (
                    Event::Mouse(mouse::Event::CursorMoved { position: end }),
                    end,
                ),
                (
                    Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                    end,
                ),
                (command("c"), end),
            ] {
                let mut messages = Vec::new();
                let mut shell = Shell::new(&mut messages);
                element.as_widget_mut().update(
                    &mut tree,
                    &event,
                    Layout::new(&node),
                    mouse::Cursor::Available(pointer),
                    &renderer,
                    &mut clipboard,
                    &mut shell,
                    &viewport,
                );
                assert!(
                    shell.is_event_captured(),
                    "actual pointer/copy ownership: {case}"
                );
                if shell.is_layout_invalid() {
                    node = element
                        .as_widget_mut()
                        .layout(&mut tree, &renderer, &limits);
                }
            }
            let end = tree
                .state
                .downcast_ref::<State>()
                .end
                .expect("actual selected endpoint");
            if reaches_end {
                assert_eq!(
                    end.byte,
                    source.len(),
                    "current visible terminal endpoint: {case}"
                );
                assert_eq!(
                    clipboard.0, source,
                    "LF/CRLF copied without normalization: {case}"
                );
            } else {
                assert!(
                    end.byte < current_source.len(),
                    "clipped or stale source cannot claim terminal end: {case}"
                );
            }
        }
        // A press INSIDE a blank row still begins before its newline;
        // only a real drag past the fully visible boundary owns its end.
        let (mut element, limits) = make(bottom, 400.0, &source);
        let mut tree = Tree::new(&element);
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let point = Point::new(last.x + 5.0, last.y + last.height / 2.0);
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Layout::new(&node),
            mouse::Cursor::Available(point),
            &renderer,
            &mut ClipboardText::default(),
            &mut Shell::new(&mut messages),
            &Rectangle::with_size(Size::new(300.0, 400.0)),
        );
        assert_eq!(
            tree.state.downcast_ref::<State>().anchor.unwrap().byte,
            prefix.len()
        );
    }
}

/// An outside press leaves the cold transcript unread. A press on text
/// anchors in the mounted paragraph and requests the catalog.
#[test]
fn only_selecting_text_catalogs_the_transcript() {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let text = "a transcript to select from";
    let identity = logical_identity("catalogued", &[0]);
    let content = scroll::transcript(
        selectable_prose::logical_text(
            vec![iced::widget::text::Span::new(text.to_owned())].into(),
            14.0.into(),
            iced::Font::MONOSPACE,
            target,
            None,
            selectable_prose::Logical::new(identity, 0),
        ),
        target,
        None,
        vec![],
        true,
        vec![],
    );
    let mut element = transcript_virtualized(
        content,
        target,
        None,
        None,
        Some(RequestContext {
            document: find_navigation::State::default().document_epoch(),
            building: false,
        }),
        Default::default(),
        MenuLink::default(),
    );
    let mut tree = Tree::new(&element);
    let limits = layout::Limits::new(Size::ZERO, Size::new(300.0, 200.0));
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let mut press = |point: Point| {
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Layout::new(&node),
            mouse::Cursor::Available(point),
            &renderer,
            &mut ClipboardText::default(),
            &mut Shell::new(&mut messages),
            &Rectangle::with_size(Size::new(300.0, 400.0)),
        );
        (tree.state.downcast_ref::<State>().anchor, messages)
    };
    let (anchor, messages) = press(Point::new(20.0, 300.0));
    assert!(
        anchor.is_none()
            && !messages
                .iter()
                .any(|message| matches!(message, Message::ChatUi(Action::SelectionRequested(..)))),
        "an outside press requests no catalog"
    );
    let (anchor, messages) = press(Point::new(20.0, 8.0));
    assert_eq!(
        anchor.unwrap().identity,
        identity,
        "the first press resolves immediately"
    );
    assert!(matches!(
        messages
            .iter()
            .find(|message| matches!(message, Message::ChatUi(Action::SelectionRequested(..)))),
        Some(Message::ChatUi(Action::SelectionRequested(_, None)))
    ));

    // These events run before a catalog task can reply. Copy must keep
    // the full-document request rather than the mounted text.
    let mut messages = Vec::new();
    for event in [
        Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        command("a"),
        command("c"),
    ] {
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Available(Point::new(20.0, 8.0)),
            &renderer,
            &mut ClipboardText::default(),
            &mut Shell::new(&mut messages),
            &Rectangle::with_size(Size::new(300.0, 400.0)),
        );
    }
    assert!(matches!(
        messages
            .iter()
            .find(|message| matches!(message, Message::ChatUi(Action::SelectionRequested(..)))),
        Some(Message::ChatUi(Action::SelectionRequested(
            _,
            Some(CopyRequest {
                range: CopyRange::All,
                ..
            })
        )))
    ));
}

/// What is selected in a transcript of two lines, `selected` at first, after
/// its menu is opened at each of `points` in turn.
fn menu_opened_at<const N: usize>(
    selected: Option<Range<usize>>,
    points: [(f32, f32); N],
) -> [Option<&'static str>; N] {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let text = "the first of them\nand the second";
    let identity = logical_identity("quoted", &[0]);
    let at = |byte| Endpoint { identity, byte };
    let bookmark = Rc::new(RefCell::new(Bookmark {
        anchor: selected.as_ref().map(|range| at(range.start)),
        end: selected.as_ref().map(|range| at(range.end)),
        ..Bookmark::default()
    }));
    let mut element = transcript_virtualized(
        scroll::transcript(
            selectable_prose::logical_text(
                vec![iced::widget::text::Span::new(text.to_owned())].into(),
                14.0.into(),
                iced::Font::MONOSPACE,
                target,
                None,
                selectable_prose::Logical::new(identity, 0),
            ),
            target,
            None,
            vec![],
            true,
            vec![],
        ),
        target,
        None,
        None,
        Some(RequestContext {
            document: find_navigation::State::default().document_epoch(),
            building: false,
        }),
        bookmark.clone(),
        MenuLink::default(),
    );
    let mut tree = Tree::new(&element);
    let limits = layout::Limits::new(Size::ZERO, Size::new(300.0, 200.0));
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    points.map(|(x, y)| {
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
            Layout::new(&node),
            mouse::Cursor::Available(Point::new(x, y)),
            &renderer,
            &mut ClipboardText::default(),
            &mut Shell::new(&mut Vec::new()),
            &Rectangle::with_size(Size::new(300.0, 400.0)),
        );
        let selected = *bookmark.borrow();
        selected.range().is_some().then(|| {
            let (anchor, end) = (selected.anchor.unwrap(), selected.end.unwrap());
            &text[anchor.byte..end.byte]
        })
    })
}

#[test]
fn a_menu_is_for_the_selection_it_opens_on_or_else_the_paragraph_there() {
    let first = Some("the first of them");
    let beside = (20.0, 150.0);
    assert_eq!(
        menu_opened_at(None, [beside, (20.0, 8.0), (60.0, 8.0), beside]),
        [None, first, first, first]
    );
    // On a word selected, past the middle of its last letter, and elsewhere.
    assert_eq!(
        menu_opened_at(Some(0..3), [(4.0, 8.0), (23.0, 8.0), (100.0, 8.0)]),
        [Some("the"), Some("the"), first]
    );
    // In the space after a shorter line's last letter.
    assert_eq!(
        menu_opened_at(Some(22..32), [(135.0, 26.0)]),
        [Some("the second")]
    );
}

#[test]
fn a_saved_selection_over_changed_text_is_forgotten_at_layout() {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let catalog = |text: &str| {
        let mut catalog = Catalog::builder();
        catalog.plain("rewritten", &[0], Arc::from(text));
        catalog.finish()
    };
    let saved = catalog("the words that were selected");
    let (anchor, end) = saved.endpoints().unwrap();
    let bookmark = Rc::new(RefCell::new(Bookmark {
        anchor: Some(anchor),
        end: Some(end),
        anchor_prefix: saved.fingerprint(anchor),
        end_prefix: saved.fingerprint(end),
        ..Default::default()
    }));
    // The selection's end now falls inside different words.
    let current = catalog("other words now stand there instead");
    assert_ne!(current.fingerprint(end), saved.fingerprint(end));
    let content = scroll::transcript(
        widget::text("other words now stand there instead"),
        target,
        None,
        vec![],
        true,
        vec![],
    );
    let mut element = transcript_catalogued(content, target, None, current, bookmark.clone());
    let mut tree = Tree::new(&element);
    let limits = layout::Limits::new(Size::ZERO, Size::new(400.0, 400.0));
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let forgotten = *bookmark.borrow();
    assert!(forgotten.anchor.is_none() && forgotten.end.is_none());
    assert!(forgotten.anchor_prefix.is_none() && forgotten.end_prefix.is_none());
}

/// A transcript whose answer is still arriving, shown one version at a time:
/// the rows mounted, and the catalog where one is ready for them.
struct Streaming {
    renderer: cosmic::Renderer,
    target: Target,
    documents: find_navigation::State,
    bookmark: Rc<RefCell<Bookmark>>,
    element: Element<'static, Message>,
    tree: Tree,
    node: layout::Node,
}

impl Streaming {
    const VIEW: Size = Size::new(400.0, 400.0);

    fn point(item: &str, byte: usize) -> Endpoint {
        Endpoint {
            identity: logical_identity(item, &[0]),
            byte,
        }
    }

    fn catalog(rows: &[(&str, &str)]) -> Arc<Catalog> {
        let mut catalog = Catalog::builder();
        for (item, text) in rows {
            catalog.plain(item, &[0], Arc::from(*text));
        }
        catalog.finish()
    }

    fn view(
        target: Target,
        document: find_navigation::DocumentEpoch,
        bookmark: Rc<RefCell<Bookmark>>,
        rows: &[(&str, &str)],
        catalog: Option<Arc<Catalog>>,
    ) -> Element<'static, Message> {
        let rows = rows.iter().map(|(item, text)| {
            selectable_prose::logical_text(
                vec![iced::widget::text::Span::new((*text).to_owned())].into(),
                14.0.into(),
                iced::Font::MONOSPACE,
                target,
                None,
                selectable_prose::Logical::new(logical_identity(item, &[0]), 0),
            )
        });
        transcript_virtualized(
            widget::column::with_children(rows.collect::<Vec<_>>()),
            target,
            None,
            catalog,
            Some(RequestContext {
                document,
                building: false,
            }),
            bookmark,
            MenuLink::default(),
        )
    }

    /// Shows `rows` with `anchor` to `end` selected in them.
    fn selected(
        rows: &[(&str, &str)],
        catalog: Option<Arc<Catalog>>,
        anchor: Endpoint,
        end: Endpoint,
    ) -> Self {
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let documents = find_navigation::State::default();
        let bookmark = Rc::new(RefCell::new(Bookmark {
            anchor: Some(anchor),
            end: Some(end),
            ..Bookmark::default()
        }));
        let element = Self::view(
            target,
            documents.document_epoch(),
            bookmark.clone(),
            rows,
            catalog,
        );
        let tree = Tree::new(&element);
        let mut shown = Self {
            renderer: crate::app::tests::headless_renderer(),
            target,
            documents,
            bookmark,
            element,
            tree,
            node: layout::Node::default(),
        };
        shown.lay_out();
        shown
    }

    fn lay_out(&mut self) {
        self.node = self.element.as_widget_mut().layout(
            &mut self.tree,
            &self.renderer,
            &layout::Limits::new(Size::ZERO, Self::VIEW),
        );
    }

    /// A chunk arrives and is drawn.
    fn chunk(&mut self, rows: &[(&str, &str)], catalog: Option<Arc<Catalog>>) {
        self.documents.changed_document();
        self.element = Self::view(
            self.target,
            self.documents.document_epoch(),
            self.bookmark.clone(),
            rows,
            catalog,
        );
        self.tree.diff(self.element.as_widget_mut());
        self.lay_out();
    }

    fn send(&mut self, event: &Event, pointer: Point) -> Vec<Message> {
        let mut messages = Vec::new();
        self.element.as_widget_mut().update(
            &mut self.tree,
            event,
            Layout::new(&self.node),
            mouse::Cursor::Available(pointer),
            &self.renderer,
            &mut ClipboardText::default(),
            &mut Shell::new(&mut messages),
            &Rectangle::with_size(Self::VIEW),
        );
        messages
    }

    /// Presses Ctrl+C, and gives the copy it asks for.
    fn copy(&mut self) -> Option<CopyRequest> {
        let state = self.state();
        state.focused = true;
        keyboard_owner::claim(state.identity);
        self.send(&command("c"), Point::new(4.0, 8.0))
            .into_iter()
            .find_map(|message| match message {
                Message::ChatUi(Action::SelectionRequested(_, copy)) => copy,
                _ => None,
            })
    }

    fn state(&mut self) -> &mut State {
        self.tree.state.downcast_mut::<State>()
    }

    /// What each mounted row highlights.
    fn painted(&self) -> Vec<(usize, usize)> {
        fn collect(tree: &Tree, painted: &mut Vec<(usize, usize)>) {
            if tree.tag == tree::Tag::of::<Prose>() {
                let prose = tree.state.downcast_ref::<Prose>();
                painted.push((prose.anchor, prose.end));
            }
            for child in &tree.children {
                collect(child, painted);
            }
        }
        let mut painted = Vec::new();
        collect(&self.tree, &mut painted);
        painted
    }
}

/// What `request` puts on the clipboard, read from `catalog`.
fn copied(request: CopyRequest, target: Target, catalog: Arc<Catalog>) -> Option<String> {
    use iced::futures::StreamExt;
    let mut effects = iced::runtime::task::into_stream(request.copy(target, move || catalog))?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            while let Some(effect) = effects.next().await {
                if let Some(text) = super::super::tests::clipboard_text(effect) {
                    return Some(text);
                }
            }
            None
        })
}

/// The start of the selection is out of view, so nothing mounted can check it
/// until the catalog catches up with the chunk.
#[test]
fn a_highlight_stays_through_a_chunk_that_leaves_an_end_unchecked() {
    let _context = text_copy::isolated_context();
    let above = ("above", "a paragraph out of view");
    let before = ("answer", "the words selected");
    let after = ("answer", "the words selected, and more");
    let (anchor, end) = (Streaming::point("above", 2), Streaming::point("answer", 9));
    let mut shown = Streaming::selected(
        &[before],
        Some(Streaming::catalog(&[above, before])),
        anchor,
        end,
    );
    assert_eq!(shown.painted(), [(0, 9)]);

    shown.chunk(&[after], None);
    assert_eq!(shown.painted(), [(0, 9)], "layout");
    let request = shown.copy().expect("the selection is still there to copy");
    assert_eq!(shown.painted(), [(0, 9)], "Ctrl+C");
    let current = Streaming::catalog(&[above, after]);
    assert_eq!(
        copied(request, shown.target, current.clone()).as_deref(),
        Some("paragraph out of view\n\nthe words")
    );

    // A drag goes on through it, with its first end out of view.
    shown.state().dragging = true;
    let at = Point::new(60.0, 8.0);
    for event in [
        Event::Mouse(mouse::Event::CursorMoved { position: at }),
        Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
    ] {
        shown.send(&event, at);
        assert_eq!(shown.painted(), [(0, 9)], "{event:?}");
    }
    let state = shown.state();
    assert_eq!(state.anchor, Some(anchor));
    let end = state.end.unwrap();
    assert!(end.byte > 0 && end != Streaming::point("answer", 9));

    // The catalog places the end the drag was let go at.
    shown.chunk(&[after], Some(current));
    assert_eq!(shown.painted(), [(0, end.byte)]);
}

/// The rest of what is selected is asked for once, so that has to be when the
/// application listens.
#[test]
fn a_selection_that_is_shown_again_asks_with_its_frame() {
    let mut shown = Streaming::selected(
        &[("answer", "the words selected")],
        None,
        Streaming::point("above", 2),
        Streaming::point("answer", 9),
    );
    let mut asks = |event| {
        shown
            .send(&event, Point::new(60.0, 8.0))
            .iter()
            .any(|message| {
                matches!(
                    message,
                    Message::ChatUi(Action::SelectionRequested(_, None))
                )
            })
    };
    assert!(!asks(Event::Mouse(mouse::Event::CursorLeft)));
    assert!(!asks(Event::Window(iced::window::Event::Unfocused)));
    let frame = || {
        Event::Window(iced::window::Event::RedrawRequested(
            iced::time::Instant::now(),
        ))
    };
    assert!(asks(frame()));
    assert!(!asks(frame()), "once");
}

#[test]
fn a_highlight_goes_once_the_text_under_it_is_known_to_have_changed() {
    let above = ("above", "a paragraph out of view");
    let before = ("answer", "the words selected");
    let selected = || {
        Streaming::selected(
            &[before],
            Some(Streaming::catalog(&[above, before])),
            Streaming::point("above", 2),
            Streaming::point("answer", 9),
        )
    };
    // The mounted end reads otherwise.
    let mut shown = selected();
    shown.chunk(&[("answer", "other words now stand here")], None);
    assert_eq!(shown.painted(), [(0, 0)]);
    assert!(shown.state().anchor.is_none());
    assert!(shown.bookmark.borrow().range().is_none());
    assert!(shown.copy().is_none());

    // The end out of view does, which the catalog finds.
    let mut shown = selected();
    shown.chunk(&[before], None);
    assert_eq!(shown.painted(), [(0, 9)]);
    let rewritten = Streaming::catalog(&[("above", "something else there"), before]);
    shown.chunk(&[before], Some(rewritten));
    assert_eq!(shown.painted(), [(0, 0)]);
    assert!(shown.state().anchor.is_none());

    // A press elsewhere takes it away without waiting for the catalog.
    let mut shown = selected();
    shown.chunk(&[before], None);
    shown.send(
        &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
        Point::new(4.0, 390.0),
    );
    assert_eq!(shown.painted(), [(0, 0)]);
}

/// The row now draws another paragraph, which begins as the last one did.
#[test]
fn a_row_reused_for_other_text_keeps_no_highlight() {
    let above = ("above", "a paragraph out of view");
    let before = ("answer", "the words selected");
    let mut shown = Streaming::selected(
        &[before],
        Some(Streaming::catalog(&[above, before])),
        Streaming::point("above", 2),
        Streaming::point("answer", 9),
    );
    shown.chunk(&[("another", "the words selected elsewhere")], None);
    assert_eq!(shown.painted(), [(0, 0)]);
    assert!(
        shown.state().anchor.is_some(),
        "the selection itself waits for the catalog"
    );
}

/// Selected before the first catalog, past what a layout reads of a block.
#[test]
fn a_selection_far_into_a_block_outlives_the_chunks_before_its_first_catalog() {
    let text = "0123456789 ".repeat(500);
    let grown = format!("{text}and more");
    let (anchor, end) = (
        Streaming::point("output", 4200),
        Streaming::point("output", 4300),
    );
    let mut shown = Streaming::selected(&[("output", &text)], None, anchor, end);
    assert_eq!(shown.painted(), [(4200, 4300)]);
    let catalog = Streaming::catalog(&[("output", &text)]);
    let saved = *shown.bookmark.borrow();
    assert_eq!(saved.anchor_prefix, catalog.fingerprint(anchor));
    assert_eq!(saved.end_prefix, catalog.fingerprint(end));

    shown.chunk(&[("output", &grown)], None);
    assert_eq!(shown.painted(), [(4200, 4300)]);
    assert_eq!(shown.state().anchor, Some(anchor));
}

/// A drag from a double or triple click, whose word or paragraph has scrolled
/// out of view when a chunk lands. It goes on the way it was going.
#[test]
fn a_drag_keeps_its_direction_while_the_word_it_began_with_is_out_of_view() {
    let away = ("away", "some words apart");
    let before = ("answer", "the words selected");
    let after = ("answer", "the words selected, and more");
    let answer = |byte| Streaming::point("answer", byte);
    for unit in [Unit::Word, Unit::Paragraph] {
        let (word, hit) = match unit {
            Unit::Paragraph => (0..away.1.len(), 0..after.1.len()),
            _ => (5..10, 0..3),
        };
        let start = Streaming::point("away", word.start);
        let end = Streaming::point("away", word.end);
        for upward in [true, false] {
            // Upward, the word is below the answer, and is anchored at its
            // far side.
            let (rows, all, anchor, kept, extended, painted) = if upward {
                (
                    [before, away],
                    [after, away],
                    end,
                    (4, before.1.len()),
                    hit.start,
                    (hit.start, after.1.len()),
                )
            } else {
                (
                    [away, before],
                    [away, after],
                    start,
                    (0, 4),
                    hit.end,
                    (0, hit.end),
                )
            };
            let mut shown = Streaming::selected(&rows, None, anchor, answer(4));
            let state = shown.state();
            state.initial = Some((start, end));
            state.unit = unit;
            state.dragging = true;

            // The answer's row is first either way once it is alone, so only
            // the upward one is the same row still.
            shown.chunk(&[after], None);
            let still = if upward { kept } else { (0, 0) };
            assert_eq!(shown.painted(), [still]);
            let at = Point::new(4.0, 8.0);
            shown.send(
                &Event::Mouse(mouse::Event::CursorMoved { position: at }),
                at,
            );
            shown.chunk(&[after], None);
            shown.send(
                &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                at,
            );
            assert_eq!(shown.painted(), [still]);
            let state = shown.state();
            assert_eq!(state.anchor, Some(anchor), "upward: {upward}");
            assert_eq!(state.end, Some(answer(extended)));
            assert!(shown.bookmark.borrow().anchor_prefix.is_some());

            shown.chunk(&[after], Some(Streaming::catalog(&all)));
            assert_eq!(shown.painted(), [painted], "upward: {upward}");
        }
    }
}

/// The word a drag began with is too far into its block for a layout to
/// check, and the drag turns round: its other side is no proof of the text.
#[test]
fn a_drag_that_turns_round_does_not_vouch_for_the_word_it_began_with() {
    let text = "0123456789 ".repeat(500);
    let rewritten = text.replacen('0', "X", 1);
    let output = |byte| Streaming::point("output", byte);
    let mut shown = Streaming::selected(&[("output", &text)], None, output(4300), output(4200));
    shown.chunk(&[("output", &rewritten)], None);
    assert!(shown.state().anchor.is_some(), "unchecked at layout");
    let state = shown.state();
    state.anchor = Some(output(4290));
    state.end = Some(output(4400));
    assert!(shown.copy().is_none());
    assert_eq!(shown.painted(), [(0, 0)]);
    assert!(shown.state().anchor.is_none());
}

/// Chunks overtake a copy. Its ends read as they did each time.
#[test]
fn an_overtaken_copy_refuses_a_paragraph_rewritten_between_its_ends() {
    let _context = text_copy::isolated_context();
    let rows = [("first", "one"), ("middle", "two"), ("last", "three")];
    let mut shown = Streaming::selected(
        &rows,
        None,
        Streaming::point("first", 0),
        Streaming::point("last", 5),
    );
    let request = shown.copy().unwrap();
    shown.documents.changed_document();
    let request = request
        .still_for(None, shown.documents.document_epoch())
        .expect("a chunk alone refuses no copy");
    let grown = [
        rows[0],
        rows[1],
        ("last", "three, and more"),
        ("next", "four"),
    ];
    assert_eq!(
        copied(request.clone(), shown.target, Streaming::catalog(&grown)).as_deref(),
        Some("one\n\ntwo\n\nthree")
    );
    let rewritten = [rows[0], ("middle", "changed"), rows[2]];
    let folded = [rows[0], rows[2]];
    for changed in [&rewritten[..], &folded[..]] {
        assert_eq!(
            copied(request.clone(), shown.target, Streaming::catalog(changed)),
            None
        );
    }
}

/// A long block mounts only a window onto its text, while its selected range
/// is told in the whole block. A copy remembers what of it was in the window.
#[test]
fn a_copy_remembers_only_the_mounted_part_of_a_long_block() {
    let window = |start, plain: &str| Block {
        start,
        block: None,
        identity: 1,
        logical: true,
        lists: Vec::new(),
        cell: None,
        plain: Arc::from(plain),
        copies: None,
        bounds: Rectangle::default(),
        visible: Some(Rectangle::default()),
        hit: 0,
        painted: 0..0,
        link: None,
    };
    let block = window(4, "two\n");
    let whole = Highlighted::of(&block, &(0..13)).unwrap();
    assert_eq!(whole.range, 4..8);
    assert_eq!(Highlighted::of(&block, &(5..13)).unwrap().range, 5..8);
    assert_eq!(Highlighted::of(&block, &(0..6)).unwrap().range, 4..6);
    assert!(Highlighted::of(&block, &(0..4)).is_none());
    assert!(Highlighted::of(&block, &(8..13)).is_none());
    assert!(Highlighted::of(&block, &(0..0)).is_none());
}

#[test]
fn native_scrolled_terminal_drag_uses_layout_frame_and_preserves_outer_clip_intent() {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let identity = logical_identity("scrolled-terminal", &[0]);
    let inner_id = Id::new("terminal-pointer-inner");
    struct ScrollEnd {
        id: Id,
        trim: f32,
        travel: f32,
    }
    impl Operation for ScrollEnd {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn scrollable(
            &mut self,
            id: Option<&Id>,
            viewport: Rectangle,
            content: Rectangle,
            _: Vector,
            state: &mut dyn operation::Scrollable,
        ) {
            if id == Some(&self.id) {
                self.travel = (content.height - viewport.height).max(0.0);
                state.scroll_to(operation::scrollable::AbsoluteOffset {
                    x: None,
                    y: Some((self.travel - self.trim).max(0.0)),
                });
            }
        }
    }
    #[derive(Default)]
    struct Rows {
        translation: Vector,
        pending: Option<Vector>,
        max_translation: f32,
        scrollables: Vec<(Rectangle, Rectangle, Vector)>,
        rows: Vec<(Rectangle, Rectangle, usize, usize, bool)>,
    }
    impl Operation for Rows {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            let before = self.translation;
            if let Some(offset) = self.pending.take() {
                self.translation += offset;
            }
            self.max_translation = self.max_translation.max(self.translation.y);
            visit(self);
            self.translation = before;
        }
        fn scrollable(
            &mut self,
            _: Option<&Id>,
            viewport: Rectangle,
            content: Rectangle,
            translation: Vector,
            _: &mut dyn operation::Scrollable,
        ) {
            self.scrollables.push((viewport, content, translation));
            self.pending = Some(translation);
        }
        fn custom(&mut self, _: Option<&Id>, bounds: Rectangle, state: &mut dyn Any) {
            if let Some(prose) = state.downcast_ref::<Prose>() {
                let logical = prose.logical.as_ref().unwrap();
                let screen = Rectangle {
                    x: bounds.x - self.translation.x,
                    y: bounds.y - self.translation.y,
                    ..bounds
                };
                self.rows.push((
                    bounds,
                    screen,
                    logical.start,
                    prose.plain.len(),
                    prose.empty_line_caret(),
                ));
            }
        }
    }
    for ending in ["\n", "\r\n"] {
        // Real physical source rows include ordinary and Bidi text. Their
        // native hit/selection path remains the ordinary clipped path.
        let source: Arc<str> = format!("αβ item שלום line{ending}{ending}")
            .repeat(300)
            .into();
        for (case, trim, host_height, reaches_end) in [
            ("visible", 0.0, 400.0, true),
            ("preceding rendered bucket", 1.0, 400.0, false),
            ("partial terminal", 2.0, 400.0, false),
            ("hidden terminal", 40.0, 400.0, false),
            ("ancestor clips native end", 0.0, 399.0, false),
            ("changed catalog tail", 0.0, 400.0, false),
            ("nonterminal catalog row", 0.0, 400.0, false),
        ] {
            let code = prose::code_text(
                source.clone(),
                None,
                14.0.into(),
                iced::Font::MONOSPACE,
                target,
                None,
                Some(selectable_prose::Logical::new(identity, 0)),
                None,
                None,
            );
            let inner = widget::scrollable(code)
                .id(inner_id.clone())
                .height(Length::Fixed(400.0))
                .width(Length::Fill);
            let content = scroll::transcript(inner, target, None, vec![], true, vec![]);
            let current_source: Arc<str> = match case {
                "changed catalog tail" => format!(
                    "{}{}",
                    &source[..source.len() - ending.len()],
                    "x".repeat(ending.len())
                )
                .into(),
                "nonterminal catalog row" => format!("{source}new").into(),
                _ => source.clone(),
            };
            let mut catalog = Catalog::builder();
            catalog.plain("scrolled-terminal", &[0], current_source.clone());
            let catalog = catalog.finish();
            let mut element =
                transcript_catalogued(content, target, None, catalog.clone(), Default::default());
            let mut tree = Tree::new(&element);
            let viewport = Rectangle::with_size(Size::new(400.0, 400.0));
            let host_viewport = Rectangle {
                height: host_height,
                ..viewport
            };
            let limits = layout::Limits::new(Size::ZERO, viewport.size());
            let mut node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            let mut scroll = ScrollEnd {
                id: inner_id.clone(),
                trim,
                travel: 0.0,
            };
            element
                .as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, &mut scroll);
            assert!(
                scroll.travel > 10_000.0,
                "real long-source native scroll travel"
            );
            node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            let mut converged = false;
            for _ in 0..8 {
                let mut observed = virtualized::UpdateViewport::default();
                element.as_widget_mut().operate(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &mut observed,
                );
                if !observed.changed {
                    converged = true;
                    break;
                }
                node = element
                    .as_widget_mut()
                    .layout(&mut tree, &renderer, &limits);
            }
            assert!(converged, "actual scrolled virtual windows converge");
            let mut rows = Rows::default();
            element
                .as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, &mut rows);
            assert!(rows.max_translation > 10_000.0);
            let terminal = rows
                .rows
                .iter()
                .find(|row| row.2 + row.3 == source.len())
                .unwrap();
            assert!(terminal.4);
            assert!(
                terminal.0.y > 10_000.0,
                "guard must use native layout precision"
            );
            let (native_viewport, content, offset) = rows
                .scrollables
                .iter()
                .find(|(_, content, _)| content.height > 10_000.0)
                .unwrap();
            if reaches_end {
                // Native translation is a rendered pixel bucket, not the
                // hidden unrounded offset. Keep the actual fixed400
                // viewport and prove current native END without calibration.
                assert_eq!(offset.y, (content.height - native_viewport.height).round());
                let row_bottom = terminal.0.y + terminal.0.height;
                let content_bottom = content.y + content.height;
                assert!(
                    row_bottom >= content_bottom.next_down()
                        && row_bottom <= content_bottom.next_up()
                );
            }
            let first = rows
                .rows
                .iter()
                .find(|row| !row.4 && row.1.y >= 0.0 && row.1.y + row.1.height <= viewport.height)
                .unwrap();
            let first_byte = first.2;
            let start = Point::new(first.1.x, first.1.y + 3.0);
            let end = Point::new(terminal.1.x + 5.0, terminal.1.y + terminal.1.height + 1.0);
            assert!(
                end.y > viewport.height,
                "raw drag intent really crosses outer clip"
            );
            // Real nested operation traversal restores its witness rather
            // than leaking the inner end to a later sibling or caller.
            let mut inactive = Read::with_catalog(Some(end), Some(catalog.clone()));
            inactive.host_clip = Some(host_viewport);
            element.as_widget_mut().operate(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &mut inactive,
            );
            assert!(inactive.rendered_end.is_none());
            assert!(inactive.clip.is_none());
            assert_eq!(inactive.translation, Vector::ZERO);
            assert!(
                inactive.blocks.last().unwrap().hit < source.len(),
                "without active drag native END cannot claim terminal bytes"
            );
            let mut clipboard = ClipboardText::default();
            for (event, pointer) in [
                (
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                    start,
                ),
                (
                    Event::Mouse(mouse::Event::CursorMoved { position: end }),
                    end,
                ),
                (
                    Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                    end,
                ),
                (command("c"), end),
            ] {
                let mut messages = Vec::new();
                let mut shell = Shell::new(&mut messages);
                element.as_widget_mut().update(
                    &mut tree,
                    &event,
                    Layout::new(&node),
                    mouse::Cursor::Available(pointer),
                    &renderer,
                    &mut clipboard,
                    &mut shell,
                    &host_viewport,
                );
                assert!(shell.is_event_captured(), "real scrolled drag/copy: {case}");
                if shell.is_layout_invalid() {
                    node = element
                        .as_widget_mut()
                        .layout(&mut tree, &renderer, &limits);
                }
            }
            let state = tree.state.downcast_ref::<State>();
            assert_eq!(
                state.anchor.unwrap().byte,
                first_byte,
                "ordinary/Bidi source row keeps native clipped hit origin"
            );
            if reaches_end {
                assert_eq!(
                    state.end.unwrap().byte,
                    source.len(),
                    "visible translated terminal: {case}"
                );
                assert_eq!(
                    clipboard.0,
                    &source[first_byte..],
                    "actual source suffix retains LF/CRLF and Bidi bytes"
                );
                let point = Point::new(terminal.1.x + 5.0, terminal.1.y + terminal.1.height / 2.0);
                let mut messages = Vec::new();
                element.as_widget_mut().update(
                    &mut tree,
                    &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                    Layout::new(&node),
                    mouse::Cursor::Available(point),
                    &renderer,
                    &mut clipboard,
                    &mut Shell::new(&mut messages),
                    &host_viewport,
                );
                assert_eq!(
                    tree.state.downcast_ref::<State>().anchor.unwrap().byte,
                    source.len() - ending.len(),
                    "translated inband blank press remains start"
                );
            } else {
                assert!(
                    state.end.unwrap().byte < source.len(),
                    "translated clipped source cannot jump to EOF: {case}"
                );
            }
        }
    }
}

#[test]
fn idle_selection_schedules_frames_before_painting_managed_and_standalone_text() {
    use iced::advanced::renderer::Headless;
    use iced::runtime::{
        UserInterface,
        user_interface::{Cache, State as UiState},
    };

    // Ctrl+A/C ownership is process-global; keep this contract independent
    // of other tests that focus a different transcript concurrently.
    const CHILD: &str = "CAGENTS_TEST_SELECTION_FRAME";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                concat!(
                    "app::chat_ui::selection::tests::",
                    "idle_selection_schedules_frames_before_painting_managed_and_standalone_text"
                ),
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    }
    for managed in [true, false] {
        let mut renderer = crate::app::tests::headless_renderer();
        let body = widget::column::with_children(vec![
            retained::kept(1, || prose("Old block")),
            retained::kept(2, || prose("hello שלום world")),
        ])
        .spacing(20);
        let element: Element<'_, Message> = if managed { surface(body) } else { body.into() };
        let size = Size::new(400.0, 120.0);
        let mut ui = UserInterface::build(element, size, Cache::new(), &mut renderer);
        let accessible = ui.a11y_nodes(mouse::Cursor::Unavailable);
        let bounds = |value: &str| {
            let r = accessible
                .root()
                .iter()
                .chain(accessible.children())
                .find(|node| node.node().value() == Some(value))
                .unwrap()
                .node()
                .bounds()
                .unwrap();
            Rectangle::new(
                Point::new(r.x0 as f32, r.y0 as f32),
                Size::new((r.x1 - r.x0) as f32, (r.y1 - r.y0) as f32),
            )
        };
        let old = bounds("Old block");
        let bidi = bounds("hello שלום world");
        let first = Point::new(old.x, old.y + 2.0);
        let first_end = Point::new(old.x + old.width - 0.1, first.y);
        let start = Point::new(bidi.x, bidi.y + 2.0);
        let end = Point::new(bidi.x + bidi.width - 0.1, start.y);
        let mut clipboard = ClipboardText::default();
        let mut pointer = first;
        let mut event = |ui: &mut UserInterface<'_, Message, cosmic::Theme, cosmic::Renderer>,
                         renderer: &mut cosmic::Renderer,
                         clipboard: &mut ClipboardText,
                         event: Event,
                         expected: Option<iced::window::RedrawRequest>| {
            if let Event::Mouse(mouse::Event::CursorMoved { position }) = &event {
                pointer = *position;
            }
            let mut messages = Vec::new();
            let (state, _) = ui.update(
                &[event],
                mouse::Cursor::Available(pointer),
                renderer,
                clipboard,
                &mut messages,
            );
            assert!(
                messages.is_empty(),
                "application messages must not supply the missing redraw"
            );
            let UiState::Updated {
                redraw_request,
                mouse_interaction,
                ..
            } = state
            else {
                panic!("widget-only selection must keep the UI current")
            };
            assert_eq!(
                mouse_interaction,
                mouse::Interaction::Text,
                "cursor changes must not supply the missing redraw"
            );
            if let Some(expected) = expected {
                assert_eq!(redraw_request, expected, "managed={managed}");
            }
        };
        let next = Some(iced::window::RedrawRequest::NextFrame);
        let wait = Some(iced::window::RedrawRequest::Wait);
        let motion = |position| Event::Mouse(mouse::Event::CursorMoved { position });
        let press = || Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
        let release = || Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));
        // Prime the Text cursor before checking the runtime's frame request.
        event(&mut ui, &mut renderer, &mut clipboard, motion(first), None);
        event(&mut ui, &mut renderer, &mut clipboard, press(), None);
        event(
            &mut ui,
            &mut renderer,
            &mut clipboard,
            motion(first_end),
            next,
        );
        event(&mut ui, &mut renderer, &mut clipboard, release(), wait);
        ui.draw(
            &mut renderer,
            &cosmic::theme::active(),
            &renderer::Style::default(),
            mouse::Cursor::Unavailable,
        );
        let before = renderer.screenshot(Size::new(400, 120), 1.0, iced::Color::WHITE);
        event(&mut ui, &mut renderer, &mut clipboard, motion(start), None);
        event(
            &mut ui,
            &mut renderer,
            &mut clipboard,
            press(),
            if managed { next } else { None },
        );
        event(&mut ui, &mut renderer, &mut clipboard, motion(end), next);
        event(&mut ui, &mut renderer, &mut clipboard, release(), wait);
        ui.draw(
            &mut renderer,
            &cosmic::theme::active(),
            &renderer::Style::default(),
            mouse::Cursor::Unavailable,
        );
        let after = renderer.screenshot(Size::new(400, 120), 1.0, iced::Color::WHITE);
        let accent = design::selection_wash(&cosmic::theme::active()).into_rgba8();
        let painted = |pixels: &[u8], bounds: Rectangle| {
            let y = (bounds.y + 1.0) as usize;
            (bounds.x.ceil() as usize..(bounds.x + bounds.width).floor() as usize).any(|x| {
                pixels[(y * 400 + x) * 4..][..4]
                    .iter()
                    .zip(accent)
                    .all(|(a, b)| a.abs_diff(b) <= 1)
            })
        };
        assert!(painted(&before, old));
        assert!(!painted(&before, bidi));
        assert!(painted(&after, bidi));
        if managed {
            assert!(
                !painted(&after, old),
                "the scheduled frame must clear the previous block"
            );
        }
        event(&mut ui, &mut renderer, &mut clipboard, command("c"), wait);
        assert_eq!(clipboard.0, "hello שלום world");
        event(&mut ui, &mut renderer, &mut clipboard, motion(start), None);
        event(&mut ui, &mut renderer, &mut clipboard, press(), next);
        event(&mut ui, &mut renderer, &mut clipboard, release(), wait);
        event(&mut ui, &mut renderer, &mut clipboard, command("a"), next);
        event(&mut ui, &mut renderer, &mut clipboard, command("a"), wait);
    }
}

#[test]
fn markdown_drag_paints_and_copies_mixed_blocks_in_both_directions() {
    use iced::advanced::renderer::{Headless, Renderer};

    let source = "# Heading\n\nParagraph α with **bold** and `inline`.\n\n- First item\n- Second item\n\n> Quoted text\n\n| A | B |\n|---|---|\n| left | right |\n\n```rust\nlet value = 42;\n```\n\nLast paragraph.";
    let expected = "Heading\n\nParagraph α with bold and inline.\n\n- First item\n- Second item\n\nQuoted text\n\nA\tB\nleft\tright\n\nlet value = 42;\n\n\nLast paragraph.";
    for reverse in [false, true] {
        let mut renderer = crate::app::tests::headless_renderer();
        let mut element = surface(rendered_markdown(source, |_| {}));
        let mut tree = Tree::new(&element);
        let limits = layout::Limits::new(Size::ZERO, Size::new(600.0, 1400.0));
        let mut node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let viewport = Rectangle::with_size(Size::new(600.0, 1400.0));
        let mut read = Read::new(None);
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut read);
        assert_eq!(read.blocks.len(), 11, "fixture must mount each block type");
        let first = read.blocks.first().unwrap().bounds;
        let last = read.blocks.last().unwrap().bounds;
        let beginning = Point::new(first.x, first.y + 1.0);
        let end = Point::new(last.x + last.width - 0.1, last.y + last.height - 1.0);
        let (start, end) = if reverse {
            (end, beginning)
        } else {
            (beginning, end)
        };
        let mut clipboard = ClipboardText::default();
        for (event, point) in [
            (
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                start,
            ),
            (
                Event::Mouse(mouse::Event::CursorMoved { position: end }),
                end,
            ),
            (
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                end,
            ),
        ] {
            let mut messages = Vec::new();
            let mut shell = Shell::new(&mut messages);
            element.as_widget_mut().update(
                &mut tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Available(point),
                &renderer,
                &mut clipboard,
                &mut shell,
                &viewport,
            );
            assert!(
                shell.is_event_captured(),
                "drag must use transcript selection"
            );
            if shell.is_layout_invalid() {
                node = element
                    .as_widget_mut()
                    .layout(&mut tree, &renderer, &limits);
            }
        }
        let state = tree.state.downcast_ref::<State>();
        let ranges = read
            .ranges(state.anchor.unwrap(), state.end.unwrap())
            .unwrap();
        assert_eq!(read.copy(&ranges), expected);
        renderer.reset(viewport);
        element.as_widget().draw(
            &tree,
            &mut renderer,
            &cosmic::theme::active(),
            &renderer::Style::default(),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &viewport,
        );
        let pixels = renderer.screenshot(Size::new(600, 1400), 1.0, iced::Color::WHITE);
        let selected = design::selection_wash(&cosmic::theme::active()).into_rgba8();
        for block in &read.blocks {
            let y = (block.bounds.y + 1.0) as usize;
            let painted = (block.bounds.x.ceil() as usize
                ..(block.bounds.x + block.bounds.width).floor() as usize)
                .any(|x| {
                    pixels[(y * 600 + x) * 4..][..4]
                        .iter()
                        .zip(selected)
                        .all(|(actual, expected)| actual.abs_diff(expected) <= 1)
                });
            assert!(
                painted,
                "selected block has no visible highlight (reverse={reverse}): {}",
                block.plain
            );
        }
    }
}

fn rendered_markdown(
    body: &str,
    change: impl FnOnce(&mut Vec<markdown::Item>),
) -> Element<'static, Message> {
    let mut cached = CachedItem::new(
        &ItemContent::Text {
            text: body.to_owned(),
            thinking: false,
            phase: chat::Phase::Final,
        },
        crate::settings::SyntaxTheme::Auto,
    );
    cached.item = Some(Arc::new(chat::Item {
        id: "selection-fixture".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Text {
            text: body.into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
        started_at: None,
        at: None,
    }));
    let mut items = cached.markdown.items().to_vec();
    change(&mut items);
    prose::items_for_test(
        &cached,
        &items,
        Target {
            card: CardId::new(),
            generation: 3,
        },
    )
}
fn read_rendered(element: &mut Element<'static, Message>, tree: &mut Tree) -> Read {
    let renderer = crate::app::tests::headless_renderer();
    let node = element.as_widget_mut().layout(
        tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(600.0, 2000.0)),
    );
    let mut read = Read::new(None);
    element
        .as_widget_mut()
        .operate(tree, Layout::new(&node), &renderer, &mut read);
    assert!(
        read.frames.is_empty(),
        "structure scope must close after traversal"
    );
    read
}
fn copy_between(read: &Read, first: usize, start: usize, last: usize, end: usize) -> String {
    let a = Endpoint {
        identity: read.blocks[first].identity,
        byte: start,
    };
    let b = Endpoint {
        identity: read.blocks[last].identity,
        byte: end,
    };
    let forward = read.copy(&read.ranges(a, b).unwrap());
    assert_eq!(read.copy(&read.ranges(b, a).unwrap()), forward);
    forward
}
#[test]
fn rendered_lists_preserve_markers_tasks_nesting_and_partial_unicode() {
    let body = "7. α first\n8. β second\n\n- [x] done\n  - nested\n- [ ] pending\n";
    let mut element = rendered_markdown(body, |_| {});
    let mut tree = Tree::new(element.as_widget());
    let read = read_rendered(&mut element, &mut tree);
    assert_eq!(
        read.blocks
            .iter()
            .map(|block| block.plain.as_ref())
            .collect::<Vec<_>>(),
        ["α first", "β second", "done", "nested", "pending"]
    );
    assert_eq!(
        copy_between(&read, 0, 0, 4, "pending".len()),
        "7. α first\n8. β second\n- [x] done\n  - nested\n- [ ] pending"
    );
    assert_eq!(
        copy_between(&read, 0, "α ".len(), 1, "β".len()),
        "first\n8. β"
    );
    assert_eq!(copy_between(&read, 3, 1, 3, 4), "est");
    let identities = read
        .blocks
        .iter()
        .map(|block| block.identity)
        .collect::<Vec<_>>();
    element = rendered_markdown(body.replace("7.", "12.").as_str(), |_| {});
    tree.diff(&mut element);
    let changed = read_rendered(&mut element, &mut tree);
    assert_eq!(
        changed
            .blocks
            .iter()
            .map(|block| block.identity)
            .collect::<Vec<_>>(),
        identities
    );
    assert_eq!(
        copy_between(&changed, 0, 0, 1, "β second".len()),
        "12. α first\n13. β second"
    );
}
#[test]
fn rendered_tables_copy_linear_intervals_empty_cells_and_delimiters() {
    let body = "| A | B | C |\n|---|---|---|\n| α | | β |\n| γ | delta | ε |\n";
    let mut element = rendered_markdown(body, |_| {});
    let mut tree = Tree::new(element.as_widget());
    let read = read_rendered(&mut element, &mut tree);
    assert_eq!(
        read.tables.values().next().unwrap().cells.len(),
        9,
        "empty cells still publish coordinates"
    );
    assert_eq!(
        copy_between(&read, 0, 0, read.blocks.len() - 1, "ε".len()),
        "A\tB\tC\nα\t\tβ\nγ\tdelta\tε"
    );
    assert_eq!(
        copy_between(&read, 1, 0, 3, "α".len()),
        "B\tC\nα",
        "a linear drag must not pad unselected outer cells"
    );
    assert_eq!(
        copy_between(&read, 3, 0, 4, 0),
        "α\t",
        "empty selected cell before a zero-byte endpoint is retained"
    );
    assert_eq!(copy_between(&read, 3, 0, 3, "α".len()), "α");
    let content = "x\ty\n\"z\"";
    let mut element = rendered_markdown(body, |items| {
        let markdown::Item::Table { rows, .. } = &mut items[0] else {
            panic!("fixture table")
        };
        rows[0].cells[1] = vec![markdown::Item::CodeBlock {
            language: None,
            code: Arc::from(content),
            source: Arc::from(content),
            reader_source: Box::new(super::reader_source::Source::new(content)),
        }];
    });
    let mut tree = Tree::new(element.as_widget());
    let read = read_rendered(&mut element, &mut tree);
    assert_eq!(
        copy_between(&read, 4, 0, 4, content.len()),
        content,
        "single-cell text is raw"
    );
    assert_eq!(
        copy_between(&read, 3, 0, 5, "β".len()),
        "α\t\"x\ty\n\"\"z\"\"\"\tβ"
    );
    let mut element = rendered_markdown(body, |items| {
        let markdown::Item::Table { rows, .. } = &mut items[0] else {
            panic!("fixture table")
        };
        rows[0].cells[1] = [content, "tail"]
            .into_iter()
            .map(|code| markdown::Item::CodeBlock {
                language: None,
                code: Arc::from(code),
                source: Arc::from(code),
                reader_source: Box::new(super::reader_source::Source::new(code)),
            })
            .collect();
    });
    let mut tree = Tree::new(element.as_widget());
    let read = read_rendered(&mut element, &mut tree);
    assert_eq!(
        copy_between(&read, 4, 0, 5, 0),
        content,
        "zero-byte endpoint in a later block must not remove the selected earlier block in its cell"
    );
}

#[test]
fn rendered_empty_tables_and_many_tables_keep_structure() {
    let body = "before\n\n| | | |\n|---|---|---|\n| | | |\n\nafter";
    let mut element = rendered_markdown(body, |_| {});
    let mut tree = Tree::new(element.as_widget());
    let read = read_rendered(&mut element, &mut tree);
    assert_eq!(read.tables.len(), 1);
    assert_eq!(
        read.blocks
            .iter()
            .filter(|block| !block.plain.is_empty())
            .count(),
        2
    );
    let last = read.blocks.len() - 1;
    assert_eq!(
        copy_between(&read, 0, 0, last, 5),
        "before\n\n\t\t\n\t\t\n\nafter"
    );
    assert_eq!(copy_between(&read, 0, 0, last, 0), "before\n\n\t\t\n\t\t");

    let body = (0..128)
        .map(|index| format!("| H{index} | B |\n|---|---|\n| V{index} | W |\n\n"))
        .collect::<String>();
    let content = markdown::Content::parse(&body);
    let mut builder = Catalog::builder();
    builder.markdown("selection-fixture", &[0], content.items());
    let catalog = builder.finish();
    assert_eq!(
        catalog.search_blocks().len(),
        512,
        "all128 tables retain all four logical cells"
    );
    let mut element = Element::new(Selection {
        content: cosmic::widget::scrollable(rendered_markdown(&body, |_| {}))
            .height(Length::Fixed(2000.0))
            .into(),
        catalog: Some(catalog),
        request: None,
        requested: std::cell::Cell::new(false),
        bookmark: None,
        menu_link: None,
        context: None,
        click_clock: iced::time::Instant::now,
    });
    let mut tree = Tree::new(element.as_widget());
    let mounted = read_rendered(&mut element, &mut tree);
    assert!(
        !mounted.tables.is_empty() && mounted.tables.len() < 128,
        "copy must not require constructing every offscreen table"
    );
    let renderer = crate::app::tests::headless_renderer();
    let viewport = Rectangle::with_size(Size::new(600.0, 2000.0));
    let limits = layout::Limits::new(Size::ZERO, viewport.size());
    let mut node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    // The real native viewport supplies geometry to the sparse columns.
    // Without this reconciliation their default tail band is deliberately
    // outside this fixture's top viewport. Mount only the visible cells.
    for pass in 0..8 {
        let mut observation = virtualized::UpdateViewport::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut observation);
        if !observation.changed {
            break;
        }
        assert!(pass < 7, "native viewport realization must converge");
        node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
    }
    // Focus through actual pointer input. Claiming the keys alone does not
    // make a transcript focused, so it never exercises the copy command.
    let mut visible = Read::new(None);
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut visible);
    assert!(
        !visible.tables.is_empty() && visible.tables.len() < 128,
        "real pointer focus must preserve sparse table mounting"
    );
    let first = visible
        .blocks
        .iter()
        .find_map(|block| {
            block
                .visible
                .and_then(|bounds| bounds.intersection(&viewport))
        })
        .unwrap_or_else(|| {
            panic!(
                "mounted={} bounds={:?} must include a cell in the real viewport",
                visible.blocks.len(),
                visible
                    .blocks
                    .iter()
                    .take(4)
                    .map(|block| (block.bounds, block.visible))
                    .collect::<Vec<_>>()
            )
        });
    let point = Point::new(
        first.x + first.width.min(8.0) / 2.0,
        first.y + first.height / 2.0,
    );
    let mut clipboard = ClipboardText::default();
    for event in [
        mouse::Event::ButtonPressed(mouse::Button::Left),
        mouse::Event::ButtonReleased(mouse::Button::Left),
    ] {
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(event),
            Layout::new(&node),
            mouse::Cursor::Available(point),
            &renderer,
            &mut clipboard,
            &mut Shell::new(&mut messages),
            &viewport,
        );
    }
    assert!(
        tree.state.downcast_ref::<State>().focused,
        "native pointer focus must precede Ctrl+A/C"
    );
    assert!(keyboard_owner::owns(
        tree.state.downcast_ref::<State>().identity
    ));
    for key in ["a", "c"] {
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &command(key),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard,
            &mut Shell::new(&mut messages),
            &viewport,
        );
    }
    assert_eq!(
        clipboard.0,
        (0..128)
            .map(|index| format!("H{index}\tB\nV{index}\tW"))
            .collect::<Vec<_>>()
            .join("\n\n")
    );
}

#[test]
fn rendered_ordered_list_continuations_nested_items_and_table_children() {
    let body = "10. first\n\n    continuation\n\n    - nested\n\n11. next";
    let mut element = rendered_markdown(body, |_| {});
    let mut tree = Tree::new(element.as_widget());
    let read = read_rendered(&mut element, &mut tree);
    assert_eq!(
        read.blocks
            .iter()
            .map(|block| block.plain.as_ref())
            .collect::<Vec<_>>(),
        ["first", "continuation", "nested", "next"]
    );
    assert_eq!(
        copy_between(&read, 0, 0, 3, 4),
        "10. first\n\n    continuation\n    - nested\n11. next"
    );
    assert_eq!(copy_between(&read, 1, 2, 1, 7), "ntinu");
    assert_eq!(copy_between(&read, 1, 0, 1, 12), "continuation");

    // Markdown's rendered item model supports a table as the first list child.
    let body = "10. placeholder\n\n| A | B |\n|---|---|\n| α | β |";
    let mut element = rendered_markdown(body, |items| {
        let table = items.pop().expect("table");
        assert!(matches!(table, markdown::Item::Table { .. }));
        let markdown::Item::List { bullets, .. } = &mut items[0] else {
            panic!("list")
        };
        let markdown::Bullet::Point { items } = &mut bullets[0] else {
            panic!("point")
        };
        *items = vec![table];
    });
    let mut tree = Tree::new(element.as_widget());
    let read = read_rendered(&mut element, &mut tree);
    assert_eq!(
        copy_between(&read, 0, 0, 3, "β".len()),
        "10. A\tB\n    α\tβ"
    );
    assert_eq!(copy_between(&read, 1, 0, 3, "β".len()), "B\nα\tβ");
    assert_eq!(copy_between(&read, 0, 0, 0, 1), "A", "one cell is raw");
    assert_eq!(copy_between(&read, 2, "α".len(), 3, "β".len()), "\tβ");
}

/// What one block of a list gives is what is highlighted: its marker and
/// indentation come only with a selection that takes from other blocks too.
#[test]
fn copying_within_one_list_item_adds_nothing() {
    let body = "- foo bar\n- [ ] later";
    let mut element = rendered_markdown(body, |_| {});
    let mut tree = Tree::new(element.as_widget());
    let read = read_rendered(&mut element, &mut tree);
    assert_eq!(copy_between(&read, 0, 0, 0, 3), "foo");
    assert_eq!(copy_between(&read, 1, 0, 1, 5), "later");
    // An end that only touches the neighbouring item takes nothing from it.
    assert_eq!(copy_between(&read, 0, 0, 1, 0), "foo bar");
    assert_eq!(copy_between(&read, 0, 7, 1, 5), "later");
    assert_eq!(copy_between(&read, 0, 0, 1, 5), "- foo bar\n- [ ] later");

    // The same off screen, where a step's code block is copied whole.
    let content = markdown::Content::parse("1. Run\n\n   ```\n   a\n     b\n   ```\n\n2. Check\n");
    let mut builder = Catalog::builder();
    builder.markdown("message", &[0], content.items());
    let catalog = builder.finish();
    let blocks = catalog.search_blocks();
    let [run, code, check] = blocks.as_slice() else {
        panic!("{blocks:?}");
    };
    assert_eq!(code.1.trim_end(), "a\n  b");
    let at = |block: &(u64, Arc<str>), byte| Endpoint {
        identity: block.0,
        byte,
    };
    let (start, end) = (at(code, 0), at(code, code.1.len()));
    for (anchor, end) in [
        (start, end),
        (end, start),
        (start, at(check, 0)),
        (at(run, run.1.len()), end),
    ] {
        assert_eq!(catalog.copy(anchor, end).as_deref(), Some(&*code.1));
    }
    assert_eq!(catalog.copy(start, at(code, 1)).as_deref(), Some("a"));
    let all = catalog
        .copy(at(run, 0), at(check, check.1.len()))
        .expect("the whole list");
    assert!(all.starts_with("1. Run\n\n   a\n     b"), "{all:?}");
    assert!(all.ends_with("\n2. Check"), "{all:?}");
}

#[test]
fn rendered_cell_lists_preserve_inner_structure_without_outer_prefix_duplication() {
    let body = "10. outside\n\n- α\n- β\n\n| A | B |\n|---|---|\n| left | right |";
    let mut element = rendered_markdown(body, |items| {
        let mut table = items.pop().expect("table");
        let list = items.pop().expect("inner list");
        assert!(matches!(list, markdown::Item::List { .. }));
        let markdown::Item::Table { rows, .. } = &mut table else {
            panic!("table")
        };
        rows[0].cells[0] = vec![list];
        let markdown::Item::List { bullets, .. } = &mut items[0] else {
            panic!("outer list")
        };
        let markdown::Bullet::Point { items } = &mut bullets[0] else {
            panic!("point")
        };
        *items = vec![table];
    });
    let mut tree = Tree::new(element.as_widget());
    let read = read_rendered(&mut element, &mut tree);
    assert_eq!(
        copy_between(&read, 0, 0, 4, 5),
        "10. A\tB\n    \"- α\n    - β\"\tright"
    );
    assert_eq!(copy_between(&read, 2, 0, 3, "β".len()), "- α\n- β");
    assert_eq!(copy_between(&read, 2, "α".len(), 3, "β".len()), "- β");
}

#[test]
fn selection_preserves_accessible_child_state_and_offset() {
    let element = surface(Element::new(crate::ui_controls::accessibility_probe::Probe));
    let tree = Tree::new(&element);
    let node = layout::Node::new(Size::new(80.0, 40.0));
    let nodes = element.as_widget().a11y_nodes(
        Layout::new(&node).with_virtual_offset(Vector::new(0.0, 37.0)),
        &tree,
        mouse::Cursor::Unavailable,
    );
    assert_eq!(nodes.root().len(), 1);
    assert_eq!(nodes.root()[0].node().label(), Some("Retained child"));
}
fn surface<'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    Element::new(Selection {
        catalog: None,
        request: None,
        requested: std::cell::Cell::new(false),
        bookmark: None,
        menu_link: None,
        content: content.into(),
        context: None,
        click_clock: iced::time::Instant::now,
    })
}
fn read() -> Read {
    let mut read = Read::new(None);
    read.blocks = ["α first", "middle\ncode", "β last"]
        .into_iter()
        .enumerate()
        .map(|(index, plain)| Block {
            start: 0,
            block: None,
            identity: index as u64 + 1,
            logical: true,
            lists: Vec::new(),
            cell: None,
            plain: Arc::from(plain),
            copies: None,
            bounds: Rectangle::default(),
            visible: Some(Rectangle::default()),
            hit: 0,
            painted: 0..0,
            link: None,
        })
        .collect();
    read
}
#[test]
fn word_and_paragraph_units_preserve_unicode_and_extend_in_both_directions() {
    let text = "cafe\u{301} naïve\nsecond line\n";
    assert_eq!(&text[Unit::Word.range(text, 2)], "cafe\u{301}");
    assert_eq!(&text[Unit::Paragraph.range(text, 2)], "cafe\u{301} naïve\n");
    let inside = "cafe\u{301}".len() - 1;
    for unit in [Unit::Character, Unit::Word, Unit::Paragraph] {
        assert_eq!(unit.range(text, inside), unit.range(text, inside - 1));
    }
    assert_eq!(
        &text[Unit::Paragraph.range(text, text.find("second").unwrap())],
        "second line\n"
    );
    let mut read = read();
    let mut state = State {
        unit: Unit::Word,
        initial: Some((
            Endpoint {
                identity: 2,
                byte: 0,
            },
            Endpoint {
                identity: 2,
                byte: 6,
            },
        )),
        ..State::default()
    };
    read.blocks[2].hit = "β ".len();
    state.extend(&read, &read.blocks[2]);
    assert_eq!(
        read.copy(
            &read
                .ranges(state.anchor.unwrap(), state.end.unwrap())
                .unwrap()
        ),
        "middle\ncode\n\nβ last"
    );
    read.blocks[0].hit = "α ".len();
    state.extend(&read, &read.blocks[0]);
    assert_eq!(
        read.copy(
            &read
                .ranges(state.anchor.unwrap(), state.end.unwrap())
                .unwrap()
        ),
        "first\n\nmiddle"
    );
}

#[test]
fn native_link_release_accepts_equal_reparsed_uri_and_refuses_changed_destination_or_target() {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 3,
    };
    let uri: markdown::Uri =
        format!("https://example.test/{}#L22", "destination".repeat(100_000)).into();
    let linked = |target, uri: markdown::Uri| {
        surface(super::super::selectable_prose::text(
            vec![iced::widget::text::Span::new("x").link(uri)].into(),
            16.0.into(),
            iced::Font::default(),
            target,
            None,
        ))
    };
    let limits = layout::Limits::new(Size::ZERO, Size::new(300.0, 100.0));
    let viewport = Rectangle::with_size(Size::new(300.0, 100.0));
    let cursor = mouse::Cursor::Available(Point::new(2.0, 10.0));
    for (changed_uri, changed_target) in [(false, false), (true, false), (false, true)] {
        let mut element = linked(target, uri.clone());
        let mut tree = Tree::new(&element);
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Layout::new(&node),
            cursor,
            &renderer,
            &mut ClipboardText::default(),
            &mut Shell::new(&mut messages),
            &viewport,
        );
        let captured = tree
            .state
            .downcast_ref::<State>()
            .link
            .as_ref()
            .expect("actual native glyph press captures link provenance");
        assert_eq!(captured.0, target);
        assert!(Arc::ptr_eq(&captured.1, &uri));
        let next_uri: markdown::Uri = if changed_uri {
            Arc::from("https://example.test/changed#L22")
        } else {
            Arc::from(uri.as_ref())
        };
        assert!(
            !Arc::ptr_eq(&next_uri, &uri),
            "a real fresh URI allocation replaces the pressed reader source"
        );
        let next_target = if changed_target {
            Target {
                generation: target.generation + 1,
                ..target
            }
        } else {
            target
        };
        let mut rebuilt = linked(next_target, next_uri);
        tree.diff(&mut rebuilt);
        let node = rebuilt
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        rebuilt.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            Layout::new(&node),
            cursor,
            &renderer,
            &mut ClipboardText::default(),
            &mut Shell::new(&mut messages),
            &viewport,
        );
        if changed_uri || changed_target {
            assert!(
                messages.is_empty(),
                "a different destination or stale Target refuses activation across the same native gesture"
            );
        } else {
            assert!(
                matches!(messages.as_slice(),[Message::ChatUi(Action::OpenSharedDocument(found,source))] if *found==target && Arc::ptr_eq(source,&uri)),
                "equal destination bytes in a reparsed allocation preserve the actual native click and original shared payload"
            );
        }
    }
}

/// Ctrl+Shift+click opens a link after an earlier click in the chat, where
/// Shift+click alone selects up to it (#6548).
#[test]
fn a_link_gesture_opens_its_link_after_an_earlier_click() {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let limits = layout::Limits::new(Size::ZERO, Size::new(300.0, 100.0));
    let viewport = Rectangle::with_size(Size::new(300.0, 100.0));
    for (modifiers, opens) in [
        (keyboard::Modifiers::SHIFT, false),
        (
            keyboard::Modifiers::COMMAND | keyboard::Modifiers::SHIFT,
            true,
        ),
    ] {
        let mut element = surface(super::super::selectable_prose::text(
            vec![
                iced::widget::text::Span::new("before "),
                iced::widget::text::Span::new("a long link").link(Arc::from("https://example.com")),
            ]
            .into(),
            16.0.into(),
            iced::Font::default(),
            target,
            None,
        ));
        let mut tree = Tree::new(&element);
        let mut node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let mut messages = Vec::new();
        let mut opened = Vec::new();
        for (at, modifiers) in [
            (Point::new(4.0, 8.0), keyboard::Modifiers::empty()),
            (Point::new(90.0, 8.0), modifiers),
        ] {
            for event in [
                Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)),
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            ] {
                let mut shell = Shell::new(&mut messages);
                element.as_widget_mut().update(
                    &mut tree,
                    &event,
                    Layout::new(&node),
                    mouse::Cursor::Available(at),
                    &renderer,
                    &mut ClipboardText::default(),
                    &mut shell,
                    &viewport,
                );
                if shell.is_layout_invalid() {
                    node = element
                        .as_widget_mut()
                        .layout(&mut tree, &renderer, &limits);
                }
            }
            opened.push(messages.iter().any(|message| {
                matches!(message, Message::ChatUi(Action::OpenSharedDocument(found, _)) if *found == target)
            }));
        }
        assert_eq!(opened, [false, opens], "{modifiers:?}");
        let state = tree.state.downcast_ref::<State>();
        assert_eq!(state.anchor == state.end, opens, "{modifiers:?}");
    }
}

#[test]
fn click_units_shift_extension_and_returned_link_drags_use_the_shared_selection() {
    thread_local! {
        static CLICK_TIME: std::cell::Cell<iced::time::Instant> =
            std::cell::Cell::new(iced::time::Instant::now());
    }
    fn next_click_time() -> iced::time::Instant {
        CLICK_TIME.with(|time| {
            let next = time.get() + std::time::Duration::from_millis(10);
            time.set(next);
            next
        })
    }
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let content = super::super::selectable_prose::text(
        vec![iced::widget::text::Span::new("one two three").link(Arc::from("https://example.com"))]
            .into(),
        16.0.into(),
        iced::Font::default(),
        target,
        None,
    );
    // Renderer/font work may exceed the real double-click deadline under
    // parallel tests. Keep the actual event path with explicit click times.
    let mut element = Element::new(Selection {
        catalog: None,
        request: None,
        requested: std::cell::Cell::new(false),
        bookmark: None,
        menu_link: None,
        content,
        context: None,
        click_clock: next_click_time,
    });
    let mut tree = Tree::new(&element);
    let limits = layout::Limits::new(Size::ZERO, Size::new(300.0, 100.0));
    let mut node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let viewport = Rectangle::with_size(Size::new(300.0, 100.0));
    let mut clipboard = ClipboardText::default();
    let mut messages = Vec::new();
    let mut send = |event: Event,
                    pointer: Point,
                    element: &mut Element<'_, Message>,
                    tree: &mut Tree,
                    node: &mut layout::Node| {
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            tree,
            &event,
            Layout::new(node),
            mouse::Cursor::Available(pointer),
            &renderer,
            &mut clipboard,
            &mut shell,
            &viewport,
        );
        if shell.is_layout_invalid() {
            *node = element.as_widget_mut().layout(tree, &renderer, &limits);
        }
    };
    let press = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
    let release = Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));
    let point = Point::new(4.0, 4.0);
    send(press.clone(), point, &mut element, &mut tree, &mut node);
    send(
        Event::Mouse(mouse::Event::CursorMoved {
            position: Point::new(90.0, 4.0),
        }),
        Point::new(90.0, 4.0),
        &mut element,
        &mut tree,
        &mut node,
    );
    send(
        Event::Mouse(mouse::Event::CursorMoved { position: point }),
        point,
        &mut element,
        &mut tree,
        &mut node,
    );
    send(release.clone(), point, &mut element, &mut tree, &mut node);
    assert!(tree.state.downcast_ref::<State>().moved);
    send(press.clone(), point, &mut element, &mut tree, &mut node);
    send(release.clone(), point, &mut element, &mut tree, &mut node);
    let mut read = Read::new(None);
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut read);
    let state = tree.state.downcast_ref::<State>();
    assert_eq!(
        read.copy(
            &read
                .ranges(state.anchor.unwrap(), state.end.unwrap())
                .unwrap()
        ),
        "one"
    );
    send(press.clone(), point, &mut element, &mut tree, &mut node);
    send(release.clone(), point, &mut element, &mut tree, &mut node);
    let state = tree.state.downcast_ref::<State>();
    assert_eq!(
        read.copy(
            &read
                .ranges(state.anchor.unwrap(), state.end.unwrap())
                .unwrap()
        ),
        "one two three"
    );
    send(
        Event::Keyboard(keyboard::Event::ModifiersChanged(
            keyboard::Modifiers::SHIFT,
        )),
        point,
        &mut element,
        &mut tree,
        &mut node,
    );
    send(
        press,
        Point::new(38.0, 4.0),
        &mut element,
        &mut tree,
        &mut node,
    );
    send(
        release,
        Point::new(38.0, 4.0),
        &mut element,
        &mut tree,
        &mut node,
    );
    let state = tree.state.downcast_ref::<State>();
    assert_eq!(
        state.anchor.unwrap().byte,
        0,
        "Shift-click keeps the original selection anchor"
    );
    assert!(state.end.unwrap().byte > 0 && state.end.unwrap().byte < "one two three".len());
    assert!(
        messages.is_empty(),
        "a moved drag returning to the link never activates it"
    );
    // Finishing a selection offers it to a middle click; a click that
    // selects nothing offers nothing, and none of them copies.
    assert_eq!(clipboard.1.len(), 3, "{:?}", clipboard.1);
    assert_eq!(clipboard.1[..2], ["one", "one two three"]);
    assert_eq!(clipboard.0, "");
}

/// Selecting text while the conversation is still being read leaves a copy
/// already asked for alone, and a middle click gets what was selected last.
#[test]
fn a_selection_reaches_the_primary_selection_without_displacing_a_copy() {
    use iced::advanced::clipboard::Kind;
    use iced::futures::StreamExt;
    use iced::runtime::{Action as Effect, clipboard};
    let _order = text_copy::isolated_context();
    let items = [test_support::said(
        "answer",
        chat::Role::Assistant,
        "Alpha beta gamma",
    )];
    let (read, _read_handle) = view::prepared_runtime_for_test(&items);
    let (start, end) = read.selection_document().0.endpoints().unwrap();
    let word = Endpoint {
        byte: start.byte + "Alpha".len(),
        ..start
    };

    let (runtime, _handle) = view::prepared_runtime_for_test(&items);
    assert!(runtime.ready_selection_catalog().is_none());
    let document = runtime.find_navigation.document_epoch();
    let request = |end, purpose| {
        let bookmark = Bookmark {
            anchor: Some(start),
            end: Some(end),
            ..Bookmark::default()
        };
        runtime.request_selection_copy(CopyRequest::of(bookmark, None, document, purpose).unwrap())
    };
    let building = request(end, Purpose::Copy);
    drop(request(end, Purpose::Primary));
    drop(request(word, Purpose::Primary));

    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let settle = |task: Task<Message>| {
        executor.block_on(async {
            match iced::runtime::task::into_stream(task) {
                Some(stream) => stream.collect::<Vec<_>>().await,
                None => Vec::new(),
            }
        })
    };
    let ready = settle(building)
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Output(cosmic::Action::App(Message::ChatUi(Action::SelectionPrepared(
                _,
                ready,
            )))) => Some(ready),
            _ => None,
        })
        .expect("the conversation was read");
    let mut copied = Vec::new();
    let mut offered = Vec::new();
    for effect in settle(runtime.accept_selection_catalog(ready).unwrap()) {
        match effect {
            Effect::Clipboard(clipboard::Action::WriteIf {
                contents,
                is_current,
                ..
            }) => {
                assert!(is_current(), "the copy is still the newest");
                copied.push(contents);
            }
            Effect::Clipboard(clipboard::Action::Write {
                target: Kind::Primary,
                contents,
            }) => offered.push(contents),
            _ => {}
        }
    }
    assert_eq!(copied, ["Alpha beta gamma"]);
    assert_eq!(offered, ["Alpha"]);
}

#[test]
fn forward_and_reverse_drag_copy_partial_endpoints_and_entire_middle_blocks() {
    let read = read();
    let start = Endpoint {
        identity: 1,
        byte: "α ".len(),
    };
    let end = Endpoint {
        identity: 3,
        byte: "β".len(),
    };
    for (anchor, end) in [(start, end), (end, start)] {
        let ranges = read.ranges(anchor, end).unwrap();
        assert_eq!(read.copy(&ranges), "first\n\nmiddle\ncode\n\nβ");
    }
}
#[test]
fn removed_or_shortened_endpoints_cancel_without_slicing_invalid_unicode() {
    let read = read();
    let end = Endpoint {
        identity: 3,
        byte: 2,
    };
    for anchor in [
        Endpoint {
            identity: 4,
            byte: 0,
        },
        Endpoint {
            identity: 1,
            byte: 99,
        },
        Endpoint {
            identity: 1,
            byte: 1,
        },
    ] {
        assert!(read.ranges(anchor, end).is_none());
    }
}
#[test]
fn drag_in_whitespace_reaches_nearest_block_and_reverse_drag_can_leave_viewport() {
    let mut read = read();
    for (index, block) in read.blocks.iter_mut().enumerate() {
        block.bounds = Rectangle {
            x: 20.0,
            y: index as f32 * 60.0,
            width: 200.0,
            height: 30.0,
        };
        block.visible = Some(block.bounds);
    }
    read.pointer = Some(Point::new(30.0, 45.0));
    assert!(read.endpoint(true).is_none());
    assert_eq!(read.endpoint(false).unwrap().identity, 1);
    read.pointer = Some(Point::new(30.0, -100.0));
    assert_eq!(read.endpoint(false).unwrap().identity, 1);
    read.pointer = Some(Point::new(30.0, 300.0));
    assert_eq!(read.endpoint(false).unwrap().identity, 3);
}

#[test]
fn changing_conversations_clears_selection_even_when_prose_is_identical() {
    let renderer = crate::app::tests::headless_renderer();
    let first = Target {
        card: CardId::new(),
        generation: 0,
    };
    let second = Target {
        card: CardId::new(),
        generation: 0,
    };
    let mut element = transcript(prose("identical response"), first, None);
    let mut tree = Tree::new(&element);
    let limits = layout::Limits::new(Size::ZERO, Size::new(400.0, 400.0));
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let mut read = Read::new(None);
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut read);
    let block = &read.blocks[0];
    let state = tree.state.downcast_mut::<State>();
    state.anchor = Some(Endpoint {
        identity: block.identity,
        byte: 0,
    });
    state.end = Some(Endpoint {
        identity: block.identity,
        byte: block.plain.len(),
    });
    state.focused = true;
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let mut replacement = transcript(prose("identical response"), second, None);
    tree.diff(&mut replacement);
    replacement
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let state = tree.state.downcast_ref::<State>();
    assert!(state.anchor.is_none());
    assert!(!state.focused);
    let prose = tree.children[0].state.downcast_ref::<Prose>();
    assert_eq!((prose.anchor, prose.end), (0, 0));
}

/// A clipboard holding one text, and each text the primary selection held.
#[derive(Default)]
pub(in crate::app) struct ClipboardText(pub(in crate::app) String, Vec<String>);
impl Clipboard for ClipboardText {
    fn read_text(
        &self,
        _: iced::advanced::clipboard::Kind,
        reply: Box<dyn FnOnce(Option<String>) + Send>,
    ) {
        reply(Some(self.0.clone()));
    }
    fn write(&mut self, kind: iced::advanced::clipboard::Kind, contents: String) {
        match kind {
            iced::advanced::clipboard::Kind::Standard => self.0 = contents,
            iced::advanced::clipboard::Kind::Primary => self.1.push(contents),
        }
    }
}
/// `key` pressed with the platform's command modifier.
pub(in crate::app) fn command(key: &str) -> Event {
    Event::Keyboard(keyboard::Event::KeyPressed {
        key: keyboard::Key::Character(key.into()),
        modified_key: keyboard::Key::Character(key.into()),
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::COMMAND,
        text: None,
        repeat: false,
    })
}
fn prose(text: &str) -> Element<'static, Message> {
    super::super::selectable_prose::text(
        vec![iced::widget::text::Span::new(text.to_owned())].into(),
        16.0.into(),
        iced::Font::default(),
        Target {
            card: CardId::new(),
            generation: 0,
        },
        None,
    )
}

#[test]
fn widget_drag_updates_retained_exchanges_and_copy_respects_focus_operations() {
    // Other gesture tests set the process-wide active selection. Keep the
    // drag and copy in one isolated process so they exercise real focus
    // arbitration without another test taking focus between these events.
    const CHILD: &str = "CAGENTS_TEST_TRANSCRIPT_FOCUS";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                concat!(
                    "app::chat_ui::selection::tests::",
                    "widget_drag_updates_retained_exchanges_and_copy_respects_focus_operations"
                ),
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    }
    let renderer = crate::app::tests::headless_renderer();
    let mut element = surface(
        widget::column::with_children(vec![
            retained::kept(1, || prose("α first")),
            retained::kept(2, || prose("middle\ncode")),
            retained::kept(3, || prose("β last")),
        ])
        .spacing(20),
    );
    let mut tree = Tree::new(&element);
    let limits = layout::Limits::new(Size::ZERO, Size::new(400.0, 400.0));
    let mut node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let viewport = Rectangle::with_size(Size::new(400.0, 400.0));
    let mut clipboard = ClipboardText::default();
    let mut read = Read::new(None);
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut read);
    let first = read.blocks[0].bounds;
    let last = read.blocks[2].bounds;
    let start = Point::new(first.x, first.y + 3.0);
    let end = Point::new(last.x + last.width + 10.0, last.y + last.height + 1.0);
    for (event, point) in [
        (
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            start,
        ),
        (
            Event::Mouse(mouse::Event::CursorMoved { position: end }),
            end,
        ),
        (
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            end,
        ),
        (command("c"), end),
    ] {
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Available(point),
            &renderer,
            &mut clipboard,
            &mut shell,
            &viewport,
        );
        assert!(shell.is_event_captured());
        if shell.is_layout_invalid() {
            node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
        }
    }
    assert_eq!(clipboard.0, "α first\n\nmiddle\ncode\n\nβ last");
    assert_eq!(clipboard.1, ["α first\n\nmiddle\ncode\n\nβ last"]);
    // Reused retained layouts must have rebuilt their highlighted spans.
    fn highlights(tree: &Tree, count: &mut usize) {
        for child in &tree.children {
            if child.tag == tree::Tag::of::<Prose>() {
                let prose = child.state.downcast_ref::<Prose>();
                assert_eq!((prose.anchor, prose.end), (0, prose.plain.len()));
                assert!(!prose.dirty);
                *count += 1;
            }
            highlights(child, count);
        }
    }
    let mut count = 0;
    highlights(&tree, &mut count);
    assert_eq!(count, 3);
    element.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut operation::focusable::focus(Id::new("chat-find")),
    );
    clipboard.0 = "find query".into();
    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    element.as_widget_mut().update(
        &mut tree,
        &command("c"),
        Layout::new(&node),
        mouse::Cursor::Available(end),
        &renderer,
        &mut clipboard,
        &mut shell,
        &viewport,
    );
    assert_eq!(clipboard.0, "find query");
    assert!(!shell.is_event_captured());

    // A selected middle block changes while the endpoints survive.
    element = surface(
        widget::column::with_children(vec![
            retained::kept(1, || prose("α first")),
            retained::kept(4, || prose("new middle block")),
            retained::kept(3, || prose("β last")),
        ])
        .spacing(20),
    );
    tree.diff(element.as_widget_mut());
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let mut count = 0;
    highlights(&tree, &mut count);
    assert_eq!(
        count, 3,
        "layout reconciles all selected blocks before another input event"
    );

    // Paging replaces an endpoint in the same positional widget tree.
    element = surface(
        widget::column::with_children(vec![
            retained::kept(5, || prose("different first")),
            retained::kept(4, || prose("new middle block")),
            retained::kept(3, || prose("β last")),
        ])
        .spacing(20),
    );
    tree.diff(element.as_widget_mut());
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert!(tree.state.downcast_ref::<State>().anchor.is_none());
    fn cleared(tree: &Tree) {
        for child in &tree.children {
            if child.tag == tree::Tag::of::<Prose>() {
                let prose = child.state.downcast_ref::<Prose>();
                assert_eq!((prose.anchor, prose.end), (0, 0));
            }
            cleared(child);
        }
    }
    cleared(&tree);
}

#[test]
fn dragging_tracks_wheel_scroll_under_a_stationary_pointer_and_stops_on_window_blur() {
    let renderer = crate::app::tests::headless_renderer();
    let mut element = surface(
        widget::scrollable(
            widget::column::with_children(
                (0..12)
                    .map(|index| prose(&format!("line {index} selection")))
                    .collect::<Vec<_>>(),
            )
            .spacing(10),
        )
        .height(100)
        .width(300),
    );
    let mut tree = Tree::new(&element);
    let limits = layout::Limits::new(Size::ZERO, Size::new(300.0, 100.0));
    let mut node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let viewport = Rectangle::with_size(Size::new(300.0, 100.0));
    let mut clipboard = ClipboardText::default();
    let pointer = Point::new(20.0, 50.0);
    let mut send = |event: Event,
                    point: Point,
                    element: &mut Element<'_, Message>,
                    tree: &mut Tree,
                    node: &mut layout::Node| {
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            tree,
            &event,
            Layout::new(node),
            mouse::Cursor::Available(point),
            &renderer,
            &mut clipboard,
            &mut shell,
            &viewport,
        );
        if shell.is_layout_invalid() {
            *node = element.as_widget_mut().layout(tree, &renderer, &limits);
        }
    };
    send(
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
        Point::new(5.0, 4.0),
        &mut element,
        &mut tree,
        &mut node,
    );
    send(
        Event::Mouse(mouse::Event::CursorMoved { position: pointer }),
        pointer,
        &mut element,
        &mut tree,
        &mut node,
    );
    let before = tree.state.downcast_ref::<State>().end;
    let now = iced::time::Instant::now();
    send(
        Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Lines { x: 0.0, y: -2.0 },
        }),
        pointer,
        &mut element,
        &mut tree,
        &mut node,
    );
    send(
        Event::Window(iced::window::Event::RedrawRequested(now)),
        pointer,
        &mut element,
        &mut tree,
        &mut node,
    );
    send(
        Event::Window(iced::window::Event::RedrawRequested(
            now + std::time::Duration::from_millis(200),
        )),
        pointer,
        &mut element,
        &mut tree,
        &mut node,
    );
    let mut read = Read::new(Some(pointer));
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut read);
    let block = read.endpoint(false).unwrap();
    let after = tree.state.downcast_ref::<State>().end;
    assert_eq!(
        after,
        Some(Endpoint {
            identity: block.identity,
            byte: block.hit
        })
    );
    assert_ne!(
        after, before,
        "scrolling changes the text under the pointer without another motion event"
    );
    let outside = Point::new(20.0, 140.0);
    send(
        Event::Mouse(mouse::Event::CursorMoved { position: outside }),
        outside,
        &mut element,
        &mut tree,
        &mut node,
    );
    let mut before_scroll = Read::new(None);
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut before_scroll);
    send(
        Event::Window(iced::window::Event::RedrawRequested(
            iced::time::Instant::now(),
        )),
        outside,
        &mut element,
        &mut tree,
        &mut node,
    );
    let mut after_scroll = Read::new(Some(Point::new(20.0, 99.99)));
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut after_scroll);
    assert!(
        after_scroll.blocks[0].bounds.y < before_scroll.blocks[0].bounds.y,
        "dragging beyond the viewport scrolls on redraw without pointer motion"
    );
    let endpoint = after_scroll.endpoint(false).unwrap();
    let after = Some(Endpoint {
        identity: endpoint.identity,
        byte: endpoint.hit,
    });
    assert_eq!(tree.state.downcast_ref::<State>().end, after);
    send(
        Event::Window(iced::window::Event::Unfocused),
        pointer,
        &mut element,
        &mut tree,
        &mut node,
    );
    assert!(!tree.state.downcast_ref::<State>().dragging);
    send(
        Event::Mouse(mouse::Event::CursorMoved {
            position: Point::new(10.0, 90.0),
        }),
        Point::new(10.0, 90.0),
        &mut element,
        &mut tree,
        &mut node,
    );
    assert_eq!(tree.state.downcast_ref::<State>().end, after);
}

/// An overlay raised during a drag, such as a tooltip or a menu, takes the
/// release, and the message's actions stay away while a drag goes on.
#[test]
fn a_drag_ends_at_the_frame_after_a_release_that_went_elsewhere() {
    let renderer = crate::app::tests::headless_renderer();
    let mut element = transcript(
        prose("some text to select"),
        Target {
            card: CardId::new(),
            generation: 0,
        },
        None,
    );
    let mut tree = Tree::new(&element);
    let viewport = Rectangle::with_size(Size::new(300.0, 100.0));
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, viewport.size()),
    );
    let point = Point::new(20.0, 8.0);
    let mut dragging_after = |event: Event| {
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Available(point),
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut Shell::new(&mut Vec::new()),
            &viewport,
        );
        tree.state.downcast_ref::<State>().dragging
    };
    let moved = Event::Mouse(mouse::Event::CursorMoved { position: point });
    let frame = Event::Window(iced::window::Event::RedrawRequested(
        iced::time::Instant::now(),
    ));
    assert!(dragging_after(Event::Mouse(mouse::Event::ButtonPressed(
        mouse::Button::Left
    ))));
    assert!(dragging_after(frame.clone()), "the button is still held");
    crate::input_trace::InputTrace::default().record(&Event::Mouse(mouse::Event::ButtonReleased(
        mouse::Button::Left,
    )));
    // The release may be on its way here, to end the drag where it was.
    assert!(dragging_after(moved));
    assert!(!dragging_after(frame));
}

#[test]
fn bottom_anchored_transcript_scrolls_toward_the_drag_and_ignores_early_redraws() {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let mut element = transcript(
        scroll::transcript(
            widget::column::with_children(
                (0..30)
                    .map(|index| prose(&format!("line {index} text")))
                    .collect::<Vec<_>>(),
            )
            .spacing(10),
            target,
            None,
            Vec::new(),
            true,
            Vec::new(),
        ),
        target,
        None,
    );
    let mut tree = Tree::new(&element);
    let limits = layout::Limits::new(Size::ZERO, Size::new(300.0, 100.0));
    let mut node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let viewport = Rectangle::with_size(Size::new(300.0, 100.0));
    let mut clipboard = ClipboardText::default();
    let mut send = |event: Event,
                    point: Point,
                    element: &mut Element<'_, Message>,
                    tree: &mut Tree,
                    node: &mut layout::Node| {
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            tree,
            &event,
            Layout::new(node),
            mouse::Cursor::Available(point),
            &renderer,
            &mut clipboard,
            &mut shell,
            &viewport,
        );
        if shell.is_layout_invalid() {
            *node = element.as_widget_mut().layout(tree, &renderer, &limits);
        }
    };
    let top = |element: &mut Element<'_, Message>, tree: &mut Tree, node: &layout::Node| {
        let mut read = Read::new(None);
        element
            .as_widget_mut()
            .operate(tree, Layout::new(node), &renderer, &mut read);
        read.blocks[0].bounds.y
    };
    let mut initial_read = Read::new(None);
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut initial_read);
    let visible = initial_read
        .blocks
        .iter()
        .filter_map(|block| block.visible)
        .find(|bounds| bounds.height > 1.0)
        .unwrap();
    send(
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
        Point::new(visible.x + 2.0, visible.y + visible.height / 2.0),
        &mut element,
        &mut tree,
        &mut node,
    );
    let outside = Point::new(5.0, -40.0);
    send(
        Event::Mouse(mouse::Event::CursorMoved { position: outside }),
        outside,
        &mut element,
        &mut tree,
        &mut node,
    );
    let before = top(&mut element, &mut tree, &node);
    let now = iced::time::Instant::now();
    send(
        Event::Window(iced::window::Event::RedrawRequested(now)),
        outside,
        &mut element,
        &mut tree,
        &mut node,
    );
    let first = top(&mut element, &mut tree, &node);
    assert!(
        first > before,
        "upward dragging scrolls toward earlier text with Anchor::End"
    );
    send(
        Event::Window(iced::window::Event::RedrawRequested(
            now + std::time::Duration::from_millis(8),
        )),
        outside,
        &mut element,
        &mut tree,
        &mut node,
    );
    assert_eq!(
        top(&mut element, &mut tree, &node),
        first,
        "stream/high-refresh redraws cannot accelerate drag scrolling"
    );
    send(
        Event::Window(iced::window::Event::RedrawRequested(
            now + std::time::Duration::from_millis(32),
        )),
        outside,
        &mut element,
        &mut tree,
        &mut node,
    );
    let second = top(&mut element, &mut tree, &node);
    assert!(
        ((second - first) - 2.0 * (first - before)).abs() < 0.1,
        "scroll movement scales with elapsed time"
    );
}

#[test]
fn nested_output_hidden_bounds_do_not_steal_the_following_paragraph_endpoint() {
    let renderer = crate::app::tests::headless_renderer();
    let output = (0..50)
        .map(|index| format!("output {index}\n"))
        .collect::<String>();
    let mut element: Element<'_, Message> = widget::column::with_children(vec![
        widget::scrollable(prose(&output))
            .height(80)
            .width(300)
            .into(),
        prose("following paragraph"),
    ])
    .spacing(space::M)
    .into();
    let mut tree = Tree::new(&element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(300.0, 300.0)),
    );
    let mut read = Read::new(None);
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut read);
    assert!(read.blocks[0].bounds.height > 300.0);
    let point = Point::new(5.0, read.blocks[1].bounds.y + 4.0);
    let mut read = Read::new(Some(point));
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut read);
    assert_eq!(
        read.endpoint(false).unwrap().identity,
        read.blocks[1].identity
    );
    assert!(
        read.blocks[0].hit < output.len() / 2,
        "an endpoint outside nested output clamps to visible lines"
    );
}

#[test]
fn streaming_tool_append_preserves_transcript_selection_endpoints() {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let theme = crate::settings::SyntaxTheme::default();
    let initial = "first λ line\nselected text\n";
    let mut block = tool_text::ToolText::update(None, initial, tool_text::Language::Plain);
    let mut element = surface(block.view(theme, None, target, None));
    let mut tree = Tree::new(&element);
    let limits = layout::Limits::new(Size::ZERO, Size::new(300.0, 300.0));
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let mut read = Read::new(None);
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut read);
    let identity = read.blocks[0].identity;
    let state = tree.state.downcast_mut::<State>();
    state.anchor = Some(Endpoint {
        identity,
        byte: "first λ line\n".len(),
    });
    state.end = Some(Endpoint {
        identity,
        byte: "first λ line\nselected".len(),
    });
    let expected = (state.anchor, state.end);
    block = tool_text::ToolText::update(
        Some(block),
        &format!("{initial}appended output\n"),
        tool_text::Language::Plain,
    );
    element = surface(block.view(theme, None, target, None));
    tree.diff(&mut element);
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let state = tree.state.downcast_ref::<State>();
    assert_eq!((state.anchor, state.end), expected);
    let mut read = Read::new(None);
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut read);
    assert_eq!(
        read.copy(
            &read
                .ranges(expected.0.unwrap(), expected.1.unwrap())
                .unwrap()
        ),
        "selected"
    );
    block = tool_text::ToolText::update(
        Some(block),
        "different source with an unrelated selection",
        tool_text::Language::Plain,
    );
    element = surface(block.view(theme, None, target, None));
    tree.diff(&mut element);
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let state = tree.state.downcast_ref::<State>();
    assert_eq!(
        (state.anchor, state.end),
        (None, None),
        "an unproven rewrite must not carry source byte endpoints"
    );
}

#[test]
fn nested_scroll_translation_and_clipping_exclude_hidden_code_from_clicks() {
    let renderer = crate::app::tests::headless_renderer();
    let id = Id::new("code");
    let mut element: Element<'_, Message> = widget::scrollable(
        widget::container(
            widget::scrollable(prose(&"long code ".repeat(30)))
                .direction(iced::widget::scrollable::Direction::Horizontal(
                    design::scrollbar(),
                ))
                .id(id.clone())
                .width(120),
        )
        .padding(20),
    )
    .height(100)
    .width(300)
    .into();
    let mut tree = Tree::new(&element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(300.0, 100.0)),
    );
    element.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut operation::scrollable::scroll_to(
            id,
            operation::scrollable::AbsoluteOffset {
                x: Some(60.0),
                y: None,
            },
        ),
    );
    let mut read = Read::new(Some(Point::new(150.0, 25.0)));
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut read);
    assert_eq!(read.blocks.len(), 1);
    assert!(read.blocks[0].bounds.x < 20.0);
    assert!(read.blocks[0].bounds.contains(read.pointer.unwrap()));
    assert!(
        read.endpoint(true).is_none(),
        "text outside the code viewport is clipped"
    );
    read.pointer = Some(Point::new(30.0, 25.0));
    assert!(read.endpoint(true).is_some());
}
#[test]
fn logical_search_data_can_leave_the_ui_thread_without_presentation_state() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<Catalog>();
    send_sync::<Vec<(u64, Arc<str>)>>();
    let content = markdown::Content::parse("Search **rendered** text.");
    let mut builder = Catalog::builder();
    builder.markdown("item", &[0], content.items());
    let catalog = builder.finish();
    let blocks = catalog.search_blocks();
    assert_eq!(blocks[0].1.as_ref(), "Search rendered text.");
    assert_eq!(
        catalog.retained_plain_bytes(),
        blocks.iter().map(|(_, text)| text.len()).sum::<usize>()
    );
}

#[test]
fn logical_catalog_uses_the_existing_structure_aware_copy_oracle() {
    for body in [
        "A **bold** paragraph.\n\n```rust\nlet value = 42;\n```\n",
        "7. α first\n8. β second\n\n- [x] done\n  - nested\n- [ ] pending\n",
        "| α | β |\n| --- | --- |\n| first | second |\n| | |\n",
        "> A quoted paragraph.\n>\n> - one\n> - two\n",
    ] {
        let content = markdown::Content::parse(body);
        let mut builder = Catalog::builder();
        builder.markdown("message", &[0], content.items());
        let catalog = builder.finish();
        let (start, end) = catalog.endpoints().unwrap();
        let mut element = rendered_markdown(body, |_| {});
        let mut tree = Tree::new(&element);
        let read = read_rendered(&mut element, &mut tree);
        let last = read.blocks.len() - 1;
        let expected = copy_between(&read, 0, 0, last, read.blocks[last].plain.len());
        assert_eq!(catalog.copy(start, end).unwrap(), expected, "{body:?}");
        assert_eq!(catalog.copy(end, start).unwrap(), expected);
    }
}

#[test]
fn logical_endpoints_survive_offscreen_eviction_and_catalog_rehydration() {
    let body = format!(
        "α first\n\n{}\n\nβ last",
        "offscreen paragraph\n\n".repeat(10000)
    );
    let build = || {
        let content = markdown::Content::parse(&body);
        let mut builder = Catalog::builder();
        builder.markdown("stable-item", &[0], content.items());
        builder.finish()
    };
    let first = build();
    let (start, end) = first.endpoints().unwrap();
    let bookmark = Bookmark {
        anchor: Some(start),
        end: Some(end),
        ..Default::default()
    };
    let expected = first.copy(start, end).unwrap();
    drop(first);
    let rehydrated = build();
    assert_eq!(
        rehydrated
            .copy(bookmark.anchor.unwrap(), bookmark.end.unwrap())
            .unwrap(),
        expected
    );
    // A sparse pointer frame has no widget for either endpoint. It can
    // still resolve the logical range without traversing hidden widgets.
    let sparse = Read::with_catalog(None, Some(rehydrated));
    let ranges = sparse
        .ranges(start, end)
        .expect("offscreen logical endpoints");
    assert!(ranges.blocks.is_empty());
    assert_eq!(sparse.copy(&ranges), expected);
}

#[test]
fn a_selection_across_paragraphs_copies_the_addresses() {
    const OPEN: &str = "https://github.com/acme/widgets/pull/20";
    let content = super::super::markdown::Content::parse_labelled(
        &format!("First {OPEN}\n\nThen [that one]({OPEN})"),
        Arc::new(super::super::pull_request_links::fixture::fixture()),
    );
    let mut builder = Catalog::builder();
    builder.markdown("message", &[0], content.items());
    let catalog = builder.finish();
    let (start, end) = catalog.endpoints().unwrap();
    assert_eq!(
        catalog.copy(start, end).unwrap(),
        format!("First {OPEN}\n\nThen that one")
    );
}
