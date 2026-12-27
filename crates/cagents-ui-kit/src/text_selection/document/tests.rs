use super::*;
use std::cell::Cell;

/// Rows of text, some of them folded out of sight and some without a line.
struct Page {
    lines: Vec<Option<&'static str>>,
    folded: Range<usize>,
    /// How many lines each row wraps onto; one for those past the end.
    wrapped: Vec<u16>,
    selection: Cell<Option<Selection>>,
}

impl Page {
    fn new(lines: &[Option<&'static str>]) -> Self {
        Self {
            lines: lines.to_vec(),
            folded: 0..0,
            wrapped: Vec::new(),
            selection: Cell::new(None),
        }
    }

    fn step(&self, motion: Motion, from: At) -> At {
        let column = column_of(self.line(0, from.row).unwrap_or(""), from.byte);
        motion.apply(self, 0, from, column, 2)
    }
}

impl Document for Page {
    fn rows(&self) -> usize {
        self.lines.len()
    }

    fn line(&self, _side: Side, row: usize) -> Option<&str> {
        self.lines.get(row).copied().flatten()
    }

    fn neighbour(&self, row: usize, forward: bool) -> Option<usize> {
        let mut row = row;
        loop {
            row = if forward {
                row.checked_add(1).filter(|row| *row < self.lines.len())?
            } else {
                row.checked_sub(1)?
            };
            if !self.folded.contains(&row) {
                return Some(row);
            }
        }
    }

    fn extent(&self, row: usize) -> (f32, f32) {
        let height = |row: usize| 10.0 * f32::from(self.wrapped.get(row).copied().unwrap_or(1));
        ((0..row).map(height).sum(), height(row))
    }

    fn selection(&self) -> Option<Selection> {
        self.selection.get()
    }

    fn select(&self, selection: Option<Selection>) {
        self.selection.set(selection);
    }

    fn has_keyboard(&self) -> bool {
        true
    }

    fn set_keyboard(&self, _held: bool) {}

    fn row_id(&self, side: Side, row: usize) -> Id {
        Id::from(format!("page-{side}-{row}"))
    }
}

const fn at(row: usize, byte: usize) -> At {
    At { row, byte }
}

#[test]
fn sideways_moves_step_whole_characters_and_cross_line_ends() {
    let page = Page::new(&[Some("e\u{301}a"), None, Some("next word")]);
    assert_eq!(page.step(Motion::Right, at(0, 0)), at(0, 3));
    assert_eq!(page.step(Motion::Left, at(0, 3)), at(0, 0));
    // A row without a line on this side is passed over.
    assert_eq!(page.step(Motion::Right, at(0, 4)), at(2, 0));
    assert_eq!(page.step(Motion::Left, at(2, 0)), at(0, 4));
    assert_eq!(page.step(Motion::WordRight, at(2, 0)), at(2, 4));
    assert_eq!(page.step(Motion::WordLeft, at(2, 9)), at(2, 5));
    // The two ends of the document hold.
    assert_eq!(page.step(Motion::Left, at(0, 0)), at(0, 0));
    assert_eq!(page.step(Motion::Right, at(2, 9)), at(2, 9));
}

#[test]
fn moves_up_and_down_keep_their_column_and_step_over_a_fold() {
    let mut page = Page::new(&[
        Some("a long line"),
        Some("x"),
        Some("hidden"),
        Some("another line"),
    ]);
    page.folded = 2..3;
    // The short line between doesn't shorten the run.
    let first = Motion::Down.apply(&page, 0, at(0, 6), 6, 2);
    assert_eq!(first, at(1, 1));
    assert_eq!(Motion::Down.apply(&page, 0, first, 6, 2), at(3, 6));
    assert_eq!(page.step(Motion::PageDown, at(0, 6)), at(3, 6));
    // Past the last line the caret goes to its end.
    assert_eq!(page.step(Motion::Down, at(3, 2)), at(3, 12));
    assert_eq!(page.step(Motion::Up, at(0, 2)), at(0, 0));
}

#[test]
fn everything_begins_and_ends_on_rows_with_a_line() {
    let page = Page::new(&[None, Some("one"), None, Some("two"), None]);
    let all = everything(&page, 0).unwrap();
    assert_eq!((all.anchor, all.head), (at(1, 0), at(3, 3)));
    page.select(Some(all));
    assert_eq!(page.selected_text().as_deref(), Some("one\ntwo"));
    assert_eq!(everything(&Page::new(&[None]), 0), None);
    assert_eq!(everything(&Page::new(&[]), 0), None);
}

#[test]
fn a_row_draws_its_part_of_the_selection() {
    let page = Page::new(&[Some("first"), Some(""), Some("third")]);
    // Made backwards: the caret is at the first end.
    page.select(Some(Selection {
        side: 0,
        anchor: at(2, 2),
        head: at(0, 3),
    }));
    assert_eq!(
        page.mark(0, 0),
        RowMark {
            selected: 3..5,
            line_end: true,
            caret: Some(3),
        }
    );
    // An empty line shows by the end drawn after it.
    assert_eq!(
        page.mark(0, 1),
        RowMark {
            selected: 0..0,
            line_end: true,
            caret: None,
        }
    );
    assert_eq!(
        page.mark(0, 2),
        RowMark {
            selected: 0..2,
            line_end: false,
            caret: None,
        }
    );
    assert_eq!(page.mark(1, 1), RowMark::default());
    assert_eq!(page.selected_text().as_deref(), Some("st\n\nth"));
    assert!(page.covers(&(1..2)));
    assert!(!page.covers(&(0..1)));
}

/// A line keeps its beginning whenever the match fits beside it, and is
/// otherwise scrolled no further than the match needs.
#[test]
fn a_match_scrolls_its_line_no_further_than_it_needs() {
    assert_eq!(offset_showing(300.0, 350.0, 400.0), 0.0);
    assert_eq!(offset_showing(500.0, 550.0, 400.0), 174.0);
    // Wider than the column: it shows from where it begins.
    assert_eq!(offset_showing(500.0, 1200.0, 400.0), 476.0);
    assert_eq!(offset_showing(0.0, 1200.0, 400.0), 0.0);
}

/// A page goes as far as the screen shows, however its rows wrap.
#[test]
fn a_page_is_as_long_as_the_screen_whatever_its_rows_wrap_onto() {
    let mut page = Page::new(&[Some("text"); 40]);
    assert_eq!(page_rows(&page, 0, 0, page.extent(0).0, 100.0, true), 9);
    assert_eq!(page_rows(&page, 0, 20, page.extent(20).0, 100.0, false), 9);
    page.wrapped = [1, 4].repeat(20);
    // The tops of rows 2 and 4 are 50 and 100 down, and 90 is as far as it goes.
    assert_eq!(page_rows(&page, 0, 0, page.extent(0).0, 100.0, true), 3);
    assert_eq!(page_rows(&page, 0, 1, page.extent(1).0, 100.0, true), 3);
    assert_eq!(page_rows(&page, 0, 5, page.extent(5).0, 100.0, false), 3);
}

/// However often frames come, a drag held past the edge goes as far in the
/// same time, and it starts anew once back inside.
#[test]
fn a_drag_past_the_edge_scrolls_as_fast_at_any_frame_rate() {
    let viewport = Rectangle::with_size(iced::Size::new(100.0, 100.0));
    let below = Some(Point::new(50.0, 140.0));
    let start = std::time::Instant::now();
    let gone = |frame: u64| {
        let mut edge = EdgeScroll::default();
        let steps = (0..960 / frame).filter_map(|index| {
            let now = start + std::time::Duration::from_millis(index * frame);
            edge.step(now, below, viewport)
        });
        steps.sum::<f32>()
    };
    let [fast, slow] = [gone(8), gone(32)];
    assert!((fast - 720.0).abs() < 1.0, "{fast}");
    assert!((slow - fast).abs() < 20.0, "{slow}");

    let mut edge = EdgeScroll::default();
    assert_eq!(edge.step(start, below, viewport), Some(12.0));
    assert_eq!(edge.step(start, below, viewport), Some(0.0));
    let inside = Some(Point::new(50.0, 50.0));
    assert_eq!(edge.step(start, inside, viewport), None);
    assert_eq!(edge.step(start, below, viewport), Some(12.0));
    assert_eq!(edge.step(start, None, viewport), None);
}

/// A row taller than the screen has no place where all of it shows, so it is
/// left where the reader has it.
#[test]
fn a_row_scrolls_into_view_and_a_taller_one_stays_once_there() {
    assert_eq!(row_scroll(50.0, 10.0, 0.0, 100.0), 0.0);
    assert_eq!(row_scroll(20.0, 10.0, 50.0, 100.0), -30.0);
    assert!(row_scroll(200.0, 10.0, 50.0, 100.0) > 60.0 - 0.1);
    assert_eq!(row_scroll(0.0, 900.0, 300.0, 100.0), 0.0);
    assert_eq!(row_scroll(500.0, 900.0, 300.0, 100.0), 200.0);
}

/// A row that wraps onto more lines than the screen has is read like any
/// other text: a line at a time, and by pages that pass over none of it.
#[test]
fn the_keys_read_a_wrapped_row_line_by_line() {
    use cosmic::iced::advanced::{clipboard::Null, layout};
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{event, widget};

    const LINE: f32 = 10.0;
    const SCREEN: Size = Size::new(200.0, 10.0 * LINE);
    let words: Vec<_> = (0..150).map(|word| format!("word{word:03}")).collect();
    let long: &'static str = Box::leak(words.join(" ").into_boxed_str());
    // What a row says of its line ending isn't its text, and here is long
    // enough to wrap onto a line of its own.
    let ending: &'static str = Box::leak(format!(" [{}]", "e".repeat(34)).into_boxed_str());
    let code = |text: &'static str, ending: &'static str| {
        rich::<(), ()>(vec![Span::new(text), Span::new(ending)])
            .size(8.0)
            .font(Font::MONOSPACE)
            .line_height(LineHeight::Absolute(LINE.into()))
            .wrapping(Wrapping::Word)
    };
    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let texts = ["first", long, "last"];
    let mut page = Page::new(&texts.map(Some));
    let lines = {
        let mut text: Element<'_, ()> = code(long, "").into();
        let mut tree = Tree::new(text.as_widget());
        let limits = layout::Limits::new(Size::ZERO, Size::new(SCREEN.width, f32::INFINITY));
        let node = text.as_widget_mut().layout(&mut tree, &renderer, &limits);
        (node.size().height / LINE).round() as u16
    };
    assert!(lines > 25, "{lines}");
    page.wrapped = vec![1, lines + 1, 1];
    let page = Rc::new(page);
    let rows = widget::Column::with_children(texts.into_iter().enumerate().map(|(row, text)| {
        let shared: Rc<dyn Document> = page.clone();
        let ending = if row == 1 { ending } else { "" };
        code(text, ending).row(shared, 0, row).into()
    }))
    .width(SCREEN.width);
    let id = Id::from("page");
    let content: Element<'_, ()> = document(
        widget::scrollable(rows)
            .width(SCREEN.width)
            .height(SCREEN.height),
        page.clone(),
        id.clone(),
        "Page".into(),
        vec![Column {
            side: 0,
            left: 0.0,
            right: SCREEN.width,
        }],
    );
    let mut ui = UserInterface::build(content, SCREEN, Cache::new(), &mut renderer);
    ui.operate(&renderer, &mut operation::focusable::focus::<()>(id));
    page.select(Some(Selection::caret(0, at(0, 0))));
    let mut press = |key: Named| {
        let key = keyboard::Key::Named(key);
        let (_, statuses) = ui.update(
            &[
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: key.clone(),
                    modified_key: key,
                    physical_key: keyboard::key::Physical::Unidentified(
                        keyboard::key::NativeCode::Unidentified,
                    ),
                    location: keyboard::Location::Standard,
                    modifiers: keyboard::Modifiers::empty(),
                    text: None,
                    repeat: false,
                }),
                Event::Window(window::Event::RedrawRequested(std::time::Instant::now())),
            ],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut Null,
            &mut Vec::new(),
        );
        assert_eq!(statuses[0], event::Status::Captured);
        page.selection().unwrap().head
    };

    let starts: Vec<_> = (0..lines).map(|_| press(Named::ArrowDown)).collect();
    assert_eq!(starts[0], at(1, 0));
    assert!(starts.is_sorted_by(|above, below| above < below));
    assert!(
        starts
            .iter()
            .all(|start| start.row == 1 && long[start.byte..].starts_with("word")),
        "each is where a line begins: {starts:?}"
    );
    assert_eq!(press(Named::ArrowDown), at(2, 0));
    assert_eq!(press(Named::ArrowUp), starts[starts.len() - 1]);
    assert_eq!(press(Named::ArrowUp), starts[starts.len() - 2]);

    assert_eq!(press(Named::PageUp).row, 1);
    while press(Named::PageUp) != at(0, 0) {}
    let line = |head: At| match head.row {
        0 => 0,
        1 => 1 + starts.iter().position(|start| *start == head).unwrap(),
        _ => 1 + starts.len(),
    };
    let (mut from, mut pages) = (0, 0);
    loop {
        let to = line(press(Named::PageDown));
        assert!(to > from && to - from < 10, "from line {from} to {to}");
        from = to;
        pages += 1;
        if from > starts.len() {
            break;
        }
    }
    assert!(pages <= starts.len() / 9 + 2, "{pages} pages");

    // From the end of the text, whose mark is on a line of its own.
    page.select(Some(Selection::caret(0, at(1, long.len()))));
    let above = press(Named::ArrowUp);
    assert_eq!(above.row, 1, "no line of the row is passed over");
    assert!(above >= starts[starts.len() - 2] && above.byte < long.len());
}

#[test]
fn each_platforms_own_keys_move_the_caret() {
    use keyboard::Modifiers as Held;
    for (key, held, macos, linux) in [
        (
            Named::ArrowLeft,
            Held::empty(),
            Some(Motion::Left),
            Some(Motion::Left),
        ),
        (Named::ArrowLeft, Held::ALT, Some(Motion::WordLeft), None),
        (
            Named::ArrowRight,
            Held::ALT | Held::SHIFT,
            Some(Motion::WordRight),
            None,
        ),
        (Named::ArrowRight, Held::LOGO, Some(Motion::LineEnd), None),
        (Named::ArrowUp, Held::LOGO, Some(Motion::First), None),
        (Named::ArrowDown, Held::LOGO, Some(Motion::Last), None),
        (Named::ArrowLeft, Held::LOGO | Held::CTRL, None, None),
        (Named::ArrowLeft, Held::CTRL, None, Some(Motion::WordLeft)),
        (Named::Home, Held::CTRL, None, Some(Motion::First)),
        (Named::ArrowUp, Held::CTRL, None, None),
    ] {
        let read = |mac| Motion::from_key_on(&keyboard::Key::Named(key), held, mac);
        assert_eq!(read(true), macos, "{key:?} {held:?} on macOS");
        assert_eq!(read(false), linux, "{key:?} {held:?} on Linux");
    }
}

/// The first Escape only takes the selection away, so what is around the
/// document doesn't have that key yet, and a screen reader hears so.
#[test]
fn a_document_says_while_some_of_it_is_selected() {
    use cosmic::iced::advanced::clipboard::Null;
    use cosmic::iced::event::Status;
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::widget;
    use iced_accessibility::accesskit::Role;

    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let page = Rc::new(Page::new(&[Some("a line")]));
    let id = Id::from("page");
    let content = document(
        widget::Space::new().width(100).height(10),
        page.clone(),
        id.clone(),
        "Page".into(),
        Vec::new(),
    );
    let mut ui = UserInterface::build(
        crate::interaction::focus_reported(content, |found| {
            found.map(|found| found.has_selection())
        }),
        Size::new(100.0, 10.0),
        Cache::new(),
        &mut renderer,
    );
    ui.operate(&renderer, &mut operation::focusable::focus::<()>(id));
    let described = |ui: &UserInterface<'_, bool, Theme, Renderer>| {
        let nodes = ui.a11y_nodes(mouse::Cursor::Unavailable);
        nodes
            .root()
            .iter()
            .chain(nodes.children())
            .find(|node| node.node().role() == Role::Document)
            .and_then(|node| node.node().description().map(str::to_owned))
    };
    let mut send = |ui: &mut UserInterface<'_, bool, Theme, Renderer>, event: Event| {
        let mut told = Vec::new();
        let (_, statuses) = ui.update(
            &[event],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut Null,
            &mut told,
        );
        (statuses[0], told)
    };
    let frame = || Event::Window(window::Event::RedrawRequested(std::time::Instant::now()));
    let escape = || {
        let key = keyboard::Key::Named(Named::Escape);
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        })
    };
    page.select(Some(Selection {
        side: 0,
        anchor: at(0, 0),
        head: at(0, 3),
    }));
    assert_eq!(send(&mut ui, frame()).1, [true]);
    let clears = "Escape: clear the selection";
    assert_eq!(described(&ui).as_deref(), Some(clears));
    assert_eq!(send(&mut ui, escape()), (Status::Captured, vec![false]));
    assert_eq!(described(&ui), None);
    assert_eq!(send(&mut ui, frame()).1, [false]);
    assert_eq!(send(&mut ui, escape()).0, Status::Ignored);
}
