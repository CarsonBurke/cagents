//! The selection and copy contract of rendered Markdown, driven through a
//! headless user interface as the pointer and keyboard would drive it.
use cosmic::iced::advanced::clipboard::{self, Clipboard};
use cosmic::iced::advanced::mouse;
use cosmic::iced::advanced::widget::{self, Operation};
use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
use cosmic::iced::widget::markdown;
use cosmic::iced::{Event, Point, Rectangle, Size, keyboard};

/// What was written to each clipboard.
#[derive(Default)]
struct Recorder(Vec<(clipboard::Kind, String)>);

impl Recorder {
    fn last(&self, kind: clipboard::Kind) -> Option<&str> {
        self.0
            .iter()
            .rev()
            .find(|(written, _)| *written == kind)
            .map(|(_, text)| text.as_str())
    }
}

impl Clipboard for Recorder {
    fn read_text(&self, _kind: clipboard::Kind, reply: Box<dyn FnOnce(Option<String>) + Send>) {
        reply(None);
    }

    fn write(&mut self, kind: clipboard::Kind, contents: String) {
        self.0.push((kind, contents));
    }
}

/// A rendered Markdown document under a simulated pointer and keyboard.
struct Preview {
    items: std::sync::Arc<[markdown::Item]>,
    fences: crate::code_fence::Fences,
    renderer: cosmic::Renderer,
    cache: Option<Cache>,
    clipboard: Recorder,
    links: Vec<markdown::Uri>,
    pointer: Point,
    theme: cosmic::Theme,
}

impl Preview {
    fn new(source: &str) -> Self {
        Self {
            items: crate::code_fence::parse(source),
            fences: crate::code_fence::Fences::default(),
            renderer: crate::ui_controls::accessibility_probe::headless_renderer(),
            cache: Some(Cache::new()),
            clipboard: Recorder::default(),
            links: Vec::new(),
            pointer: Point::ORIGIN,
            theme: cosmic::Theme::dark(),
        }
    }

    fn themed(source: &str, theme: cosmic::Theme) -> Self {
        Self {
            theme,
            ..Self::new(source)
        }
    }

    /// The rendered document's interface, borrowing only what it draws.
    fn interface<'a>(
        items: &'a [markdown::Item],
        fences: &'a crate::code_fence::Fences,
        theme: &cosmic::Theme,
        cache: &mut Option<Cache>,
        renderer: &mut cosmic::Renderer,
    ) -> UserInterface<'a, markdown::Uri, cosmic::Theme, cosmic::Renderer> {
        UserInterface::build(
            crate::code_fence::view(items, crate::design::markdown_settings(theme, 16.0), fences),
            Size::new(480.0, 600.0),
            cache.take().expect("a cache between events"),
            renderer,
        )
    }

    fn send(&mut self, event: Event) {
        let mut ui = Self::interface(
            &self.items,
            &self.fences,
            &self.theme,
            &mut self.cache,
            &mut self.renderer,
        );
        let _ = ui.update(
            &[event],
            mouse::Cursor::Available(self.pointer),
            &mut self.renderer,
            &mut self.clipboard,
            &mut self.links,
        );
        self.cache = Some(ui.into_cache());
    }

    /// Where each selectable block of the rendered document lies.
    fn blocks(&mut self) -> Vec<Rectangle> {
        struct Blocks(Vec<Rectangle>);
        impl Operation for Blocks {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn custom(
                &mut self,
                _id: Option<&widget::Id>,
                bounds: Rectangle,
                state: &mut dyn std::any::Any,
            ) {
                if state.is::<super::Selectable>() {
                    self.0.push(bounds);
                }
            }
        }
        let mut ui = Self::interface(
            &self.items,
            &self.fences,
            &self.theme,
            &mut self.cache,
            &mut self.renderer,
        );
        let mut blocks = Blocks(Vec::new());
        ui.operate(&self.renderer, &mut blocks);
        self.cache = Some(ui.into_cache());
        blocks.0
    }

    /// Just inside the end of block `index`'s last line.
    fn end_of(&mut self, index: usize) -> Point {
        let block = self.blocks()[index];
        Point::new(block.x + block.width - 0.5, block.y + block.height - 4.0)
    }

    fn move_to(&mut self, point: Point) {
        self.pointer = point;
        self.send(Event::Mouse(mouse::Event::CursorMoved { position: point }));
    }

    fn press(&mut self, point: Point) {
        self.move_to(point);
        self.send(Event::Mouse(mouse::Event::ButtonPressed(
            mouse::Button::Left,
        )));
    }

    fn release(&mut self, point: Point) {
        self.move_to(point);
        self.send(Event::Mouse(mouse::Event::ButtonReleased(
            mouse::Button::Left,
        )));
    }

    fn drag(&mut self, from: Point, to: Point) {
        self.press(from);
        self.move_to(Point::new((from.x + to.x) / 2.0, (from.y + to.y) / 2.0));
        self.release(to);
    }

    /// `letter` with the platform's command key: Ctrl, or Cmd on macOS.
    fn command(&mut self, letter: &str) {
        let key = keyboard::Key::Character(letter.into());
        self.send(Event::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::COMMAND,
            text: None,
            repeat: false,
        }));
    }

    /// The preview as drawn now, in RGBA.
    fn pixels(&mut self) -> Vec<u8> {
        use cosmic::iced::advanced::renderer::{Headless as _, Style};
        let mut ui = Self::interface(
            &self.items,
            &self.fences,
            &self.theme,
            &mut self.cache,
            &mut self.renderer,
        );
        ui.draw(
            &mut self.renderer,
            &self.theme,
            &Style::default(),
            mouse::Cursor::Unavailable,
        );
        self.cache = Some(ui.into_cache());
        self.renderer
            .screenshot(Size::new(480, 600), 1.0, cosmic::iced::Color::TRANSPARENT)
    }

    /// What the copy chord copies now, if anything.
    fn copied(&mut self) -> Option<String> {
        let before = self.clipboard.0.len();
        self.command("c");
        (self.clipboard.0.len() > before)
            .then(|| self.clipboard.last(clipboard::Kind::Standard))
            .flatten()
            .map(str::to_owned)
    }
}

/// The report's shape: a numbered item of bold text, inline code and a
/// link, with a nested bullet of inline code.
const REPORT: &str = "[Docs](https://example.test/docs) come first.\n\n\
1. `/llms-full.txt`, **expanded** `/llms.txt` — [#15481](https://example.test/pull/15481)\n   \
- Expanded `/llms.txt` and `Dataset` JSON-LD.\n";

const ALL: &str = "Docs come first.\n\n\
1. /llms-full.txt, expanded /llms.txt — #15481\n   \
- Expanded /llms.txt and Dataset JSON-LD.";

#[test]
fn a_drag_selects_across_blocks_inline_code_and_links_and_copies_them() {
    let mut preview = Preview::new(REPORT);
    // From the start of the first line, beginning on its link, to past the
    // end of the document.
    preview.drag(Point::new(1.0, 4.0), Point::new(470.0, 590.0));
    assert!(
        preview.links.is_empty(),
        "a drag from a link selects rather than opening it"
    );
    assert_eq!(
        preview.clipboard.last(clipboard::Kind::Primary),
        Some(ALL),
        "the finished selection is offered as the primary selection"
    );
    assert_eq!(preview.copied().as_deref(), Some(ALL));
}

#[test]
fn select_all_copies_the_whole_preview_once_it_was_clicked() {
    let mut preview = Preview::new(REPORT);
    preview.command("a");
    assert_eq!(
        preview.copied(),
        None,
        "keys go elsewhere until the preview is clicked"
    );
    let inside = preview.end_of(1);
    preview.press(inside);
    preview.release(inside);
    assert_eq!(preview.copied(), None, "a click selects nothing");
    preview.command("a");
    assert_eq!(preview.copied().as_deref(), Some(ALL));
}

#[test]
fn a_double_press_selects_a_word_and_a_press_outside_clears_it() {
    let mut preview = Preview::new("Selectable words here");
    let word = Point::new(4.0, 6.0);
    preview.press(word);
    preview.release(word);
    preview.press(word);
    preview.release(word);
    assert_eq!(preview.copied().as_deref(), Some("Selectable"));
    preview.press(Point::new(470.0, 590.0));
    assert_eq!(preview.copied(), None, "a press beyond the text clears it");
}

#[test]
fn shift_press_extends_the_selection() {
    let mut preview = Preview::new("First block.\n\nSecond block.");
    preview.press(Point::new(0.5, 4.0));
    preview.release(Point::new(0.5, 4.0));
    preview.send(Event::Keyboard(keyboard::Event::ModifiersChanged(
        keyboard::Modifiers::SHIFT,
    )));
    let end = preview.end_of(1);
    preview.press(end);
    preview.release(end);
    assert_eq!(
        preview.copied().as_deref(),
        Some("First block.\n\nSecond block.")
    );
}

#[test]
fn a_click_on_a_link_still_opens_it() {
    let mut preview = Preview::new(REPORT);
    let link = Point::new(6.0, 8.0);
    preview.press(link);
    preview.release(link);
    assert_eq!(preview.links, ["https://example.test/docs"]);
    assert_eq!(preview.copied(), None, "a click selects nothing");
}

#[test]
fn a_drag_from_a_blocks_end_copies_no_leading_blank_line() {
    let mut preview = Preview::new("First block.\n\nSecond block.");
    let end_of_first = preview.end_of(0);
    let end = preview.end_of(1);
    preview.drag(end_of_first, end);
    assert_eq!(preview.copied().as_deref(), Some("Second block."));
}

/// Dragging from inside an item leaves its marker behind, as the words
/// highlighted say, and the items taken from their beginning keep theirs.
#[test]
fn a_list_dragged_from_inside_an_item_keeps_the_markers_after_it() {
    let mut preview = Preview::new("- First item\n- Second item\n  - Nested item\n- Third item");
    let first = preview.blocks()[0];
    let inside = Point::new(first.x + first.width / 2.0, first.y + first.height / 2.0);
    let end = preview.end_of(2);
    preview.drag(inside, end);
    let copied = preview.copied().unwrap();
    let (rest, after) = copied.split_once('\n').unwrap();
    assert!(!rest.is_empty() && "First item".ends_with(rest), "{rest}");
    assert_ne!(rest, "First item");
    assert_eq!(after, "- Second item\n  - Nested item");

    // One item alone is its text.
    let start = Point::new(first.x + 0.5, first.y + first.height / 2.0);
    let end = preview.end_of(0);
    preview.drag(start, end);
    assert_eq!(preview.copied().as_deref(), Some("First item"));
}

#[test]
fn a_double_press_in_a_tables_second_column_selects_its_word() {
    let mut preview = Preview::new("| Name | Value |\n|---|---|\n| left | right |\n");
    // The header's two cells, then the row's.
    let cell = preview.blocks()[3];
    let word = Point::new(cell.x + 4.0, cell.y + cell.height / 2.0);
    preview.press(word);
    preview.release(word);
    preview.press(word);
    preview.release(word);
    assert_eq!(preview.copied().as_deref(), Some("right"));
}

#[test]
fn text_replaced_under_a_selection_ends_it() {
    let mut preview = Preview::new("First block.\n\nSecond block.");
    preview.drag(Point::new(0.5, 4.0), Point::new(470.0, 590.0));
    assert_eq!(
        preview.copied().as_deref(),
        Some("First block.\n\nSecond block.")
    );
    // A file reloaded from disk: the offsets would land on other words.
    preview.items = crate::code_fence::parse("Another first.\n\nAnother second.");
    let _ = preview.blocks();
    assert_eq!(preview.copied(), None);
}

#[test]
fn keys_go_to_the_selection_used_last() {
    let mut preview = Preview::new("First block.\n\nSecond block.");
    preview.drag(Point::new(0.5, 4.0), Point::new(470.0, 590.0));
    // A press in another selection, such as the chat transcript, takes the
    // keys while this one keeps what it shows.
    super::keyboard_owner::claim(super::keyboard_owner::identity());
    assert_eq!(preview.copied(), None);
}

#[test]
fn tab_stops_at_the_previews_links_and_never_at_its_text() {
    struct Stops(usize);
    impl Operation for Stops {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn focusable(
            &mut self,
            _id: Option<&widget::Id>,
            _bounds: Rectangle,
            state: &mut dyn widget::operation::Focusable,
        ) {
            self.0 += usize::from(state.is_focus_stop());
        }
    }
    let mut preview = Preview::new(REPORT);
    let settings = crate::design::markdown_settings(&cosmic::Theme::dark(), 16.0);
    let mut ui = UserInterface::build(
        crate::code_fence::view(&preview.items, settings, &preview.fences),
        Size::new(480.0, 600.0),
        preview.cache.take().expect("a cache"),
        &mut preview.renderer,
    );
    let mut stops = Stops(0);
    ui.operate(&preview.renderer, &mut stops);
    assert_eq!(
        stops.0, 2,
        "its links show the focus, and its text wouldn't"
    );
}

#[test]
fn selected_inline_code_keeps_its_chip_on_both_themes() {
    for theme in [cosmic::Theme::dark(), cosmic::Theme::light()] {
        let wash = crate::design::selection_wash(&theme);
        let chip = crate::design::code_chip_over(wash, &theme);
        let count = |pixels: &[u8], color: cosmic::iced::Color| {
            let color = color.into_rgba8();
            pixels
                .chunks_exact(4)
                .filter(|pixel| pixel.iter().zip(color).all(|(a, b)| a.abs_diff(b) <= 1))
                .count()
        };
        let mut preview = Preview::themed(REPORT, theme);
        let unselected = preview.pixels();
        assert_eq!(count(&unselected, chip), 0, "nothing is selected yet");
        preview.drag(Point::new(1.0, 4.0), Point::new(470.0, 590.0));
        let selected = preview.pixels();
        assert!(count(&selected, wash) > 0, "the selection shows its wash");
        assert!(
            count(&selected, chip) > 200,
            "selected inline code keeps a chip over the wash"
        );
    }
}

#[test]
fn a_chip_cut_by_a_wash_keeps_round_corners_only_where_they_are_its_own() {
    use super::Chip;
    use cosmic::iced::border::Radius;
    let chip = Chip {
        bounds: Rectangle::new(Point::new(10.0, 2.0), Size::new(40.0, 14.0)),
        radius: Radius::from(3.0),
    };
    // A line's wash, taller than the chip, that begins inside it.
    let part = chip
        .within(Rectangle::new(
            Point::new(30.0, 0.0),
            Size::new(100.0, 20.0),
        ))
        .expect("the wash covers part of the chip");
    assert_eq!(
        part.bounds,
        Rectangle::new(Point::new(30.0, 2.0), Size::new(20.0, 14.0))
    );
    assert_eq!(
        part.radius,
        Radius {
            top_left: 0.0,
            top_right: 3.0,
            bottom_right: 3.0,
            bottom_left: 0.0,
        }
    );
    // A wash over all of it leaves the chip whole.
    assert_eq!(
        chip.within(Rectangle::new(Point::ORIGIN, Size::new(100.0, 20.0))),
        Some(chip)
    );
    // One on another line misses it.
    assert_eq!(
        chip.within(Rectangle::new(
            Point::new(0.0, 20.0),
            Size::new(100.0, 20.0)
        )),
        None
    );
}

/// A range inside a bold span of an otherwise plain line is painted where
/// that span's glyphs are, as a find match or a selection over it must be.
#[test]
fn range_bounds_cover_a_bold_span_within_plain_text() {
    use cosmic::iced::advanced::text::Paragraph as _;
    use cosmic::iced::font::{Font, Weight};
    use cosmic::iced::widget::text::Wrapping;
    let plain = cosmic::iced::advanced::text::Span::<(), Font>::new("Before tagging, confirm the ");
    let bold = cosmic::iced::advanced::text::Span::<(), Font>::new("release notes").font(Font {
        weight: Weight::Bold,
        ..Font::default()
    });
    let after = cosmic::iced::advanced::text::Span::<(), Font>::new(" mention every change");
    let spans = [plain, bold, after];
    let paragraph = super::Paragraph::with_spans(super::text(
        &spans[..],
        Size::new(2000.0, 100.0),
        14.0.into(),
        Font::default(),
        Wrapping::Word,
        cosmic::iced::advanced::text::LineHeight::default(),
    ));
    let start = "Before tagging, confirm the ".len();
    let mut runs = Vec::new();
    super::visit_range_bounds(&paragraph, &[start..start + "release".len()], |run| {
        runs.push(run)
    });
    let mut before = Vec::new();
    super::visit_range_bounds(&paragraph, &[0..start], |run| before.push(run));
    assert_eq!(runs.len(), 1, "one run for the bold word: {runs:?}");
    assert!(runs[0].width > 20.0, "{runs:?}");
    assert!(
        (runs[0].x - (before[0].x + before[0].width)).abs() < 2.0,
        "the bold word starts where the plain text ends: {runs:?} after {before:?}"
    );
}

#[test]
fn clipped_marks_visit_only_the_rows_in_view() {
    use cosmic::iced::advanced::text::Paragraph as _;
    use cosmic::iced::font::Font;
    use cosmic::iced::widget::text::Wrapping;
    let content: String = (0..40).map(|n| format!("line {n}\n")).collect();
    let span = cosmic::iced::advanced::text::Span::<(), Font>::new(content.as_str());
    let spans = [span];
    let paragraph = super::Paragraph::with_spans(super::text(
        &spans[..],
        Size::new(400.0, f32::INFINITY),
        14.0.into(),
        Font::default(),
        Wrapping::Word,
        cosmic::iced::advanced::text::LineHeight::default(),
    ));
    let at = |n: usize| {
        let start = content.find(&format!("line {n}\n")).unwrap();
        start..start + "line".len()
    };
    let ranges = [at(2), at(30)];
    let mut all = Vec::new();
    super::visit_ranges(&paragraph, &ranges, None, |index, run| {
        all.push((index, run))
    });
    assert_eq!(all.len(), 2, "one run for each match: {all:?}");
    let thirtieth = all[1].1;
    assert!(thirtieth.y > all[0].1.y + 20.0 * all[0].1.height, "{all:?}");
    let mut visible = Vec::new();
    super::visit_ranges(
        &paragraph,
        &ranges,
        Some((thirtieth.y - 1.0, thirtieth.y + thirtieth.height)),
        |index, run| visible.push((index, run)),
    );
    assert_eq!(
        visible,
        [(1, thirtieth)],
        "only the match on the rows in view"
    );
    let mut none = Vec::new();
    super::visit_ranges(
        &paragraph,
        &ranges,
        Some((all[0].1.y + 100.0, all[0].1.y + 200.0)),
        |index, run| none.push((index, run)),
    );
    assert!(none.is_empty(), "no marked line between them: {none:?}");
}

/// A paragraph is read whole, and a link in it can be followed.
#[test]
fn a_reader_hears_a_paragraph_and_can_follow_its_link() {
    use iced_accessibility::accesskit::{Action, ActionRequest, Node, NodeId, Role, TreeId};

    let mut preview = Preview::new("Read [the guide](https://example.com/guide) first.");
    let ui = Preview::interface(
        &preview.items,
        &preview.fences,
        &preview.theme,
        &mut preview.cache,
        &mut preview.renderer,
    );
    let nodes: Vec<(NodeId, Node)> = ui.a11y_nodes(mouse::Cursor::Unavailable).into();
    preview.cache = Some(ui.into_cache());
    assert!(nodes.iter().any(|(_, node)| {
        node.role() == Role::Paragraph && node.label() == Some("Read the guide first.")
    }));
    let (target, _) = nodes
        .iter()
        .find(|(_, node)| node.role() == Role::Link && node.label() == Some("the guide"))
        .expect("the link is in the tree");
    preview.send(Event::A11y(
        widget::Id::from(target.0),
        ActionRequest {
            action: Action::Click,
            target_tree: TreeId::ROOT,
            target_node: *target,
            data: None,
        },
    ));
    assert_eq!(preview.links, ["https://example.com/guide"]);
}

/// Error output and other plain text over several lines, selected in iced's
/// own text widget: a place in a later line is a place in the whole text.
#[test]
fn plain_text_is_selected_on_the_line_that_was_pressed() {
    use cosmic::iced::advanced::renderer::{Headless as _, Style};

    let theme = cosmic::Theme::dark();
    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut clipboard = Recorder::default();
    let mut cache = Some(Cache::new());
    // Sends `events` with the pointer at `at`, and returns the frame after.
    let mut frame = |at: Point, events: &[Event]| {
        let text = cosmic::widget::text("日本語\nplain\n日本")
            .size(16)
            .line_height(cosmic::iced::Pixels(20.0))
            .selectable();
        let mut ui: UserInterface<'_, (), _, _> = UserInterface::build(
            text,
            Size::new(480.0, 600.0),
            cache.take().expect("a cache between frames"),
            &mut renderer,
        );
        let _ = ui.update(
            events,
            mouse::Cursor::Available(at),
            &mut renderer,
            &mut clipboard,
            &mut Vec::new(),
        );
        ui.draw(
            &mut renderer,
            &theme,
            &Style::default(),
            mouse::Cursor::Unavailable,
        );
        cache = Some(ui.into_cache());
        renderer.screenshot(Size::new(480, 600), 1.0, cosmic::iced::Color::TRANSPARENT)
    };
    let press = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
    let release = Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));

    for x in (2_u8..40).step_by(4) {
        let place = Point::new(x.into(), 30.0);
        frame(place, &[press.clone(), release.clone()]);
    }
    // Presses this close together count as one gesture; a press elsewhere
    // ends it.
    let plain = frame(Point::new(470.0, 590.0), std::slice::from_ref(&press));

    let end = Point::new(470.0, 50.0);
    let c = keyboard::Key::Character("c".into());
    frame(Point::new(0.5, 30.0), &[press]);
    let selected = frame(
        end,
        &[
            Event::Mouse(mouse::Event::CursorMoved { position: end }),
            release,
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: c.clone(),
                modified_key: c,
                physical_key: keyboard::key::Physical::Unidentified(
                    keyboard::key::NativeCode::Unidentified,
                ),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::COMMAND,
                text: None,
                repeat: false,
            }),
        ],
    );
    let marked: std::collections::BTreeSet<usize> = plain
        .chunks_exact(480 * 4)
        .zip(selected.chunks_exact(480 * 4))
        .enumerate()
        .filter(|(_, (before, after))| before != after)
        .map(|(row, _)| row / 20)
        .collect();
    assert_eq!(
        clipboard.last(clipboard::Kind::Standard),
        Some("plain\n日本")
    );
    assert_eq!(marked.into_iter().collect::<Vec<_>>(), [1, 2]);
}

#[test]
fn formulas_copy_as_they_were_written() {
    let source = "Let $a_1$ and \\(b_2\\) be.\n\n$$\nc\n= d\n$$\n\nDone.";
    let view = crate::code_fence::parse(source);
    let fences = crate::code_fence::Fences::default();
    let settings = crate::design::markdown_settings(&cosmic::Theme::dark(), 16.0);
    assert_eq!(
        super::structure::copied_whole(crate::code_fence::view(&view, settings, &fences)),
        source
    );
}

#[test]
fn a_formula_is_selected_whole() {
    let mut preview = Preview::new("$x^2+y^2+z^2$ then words");
    let inside = Point::new(30.0, 10.0);
    preview.press(inside);
    preview.release(inside);
    preview.press(inside);
    preview.release(inside);
    assert_eq!(preview.copied().as_deref(), Some("$x^2+y^2+z^2$"));
}

/// The formula is drawn in its box, and its TeX is not.
#[test]
fn a_formula_is_drawn_once_it_is_rasterized() {
    let mut rendered = crate::math::rendered();
    let mut preview = Preview::new("$\\Psi_{7}+\\Omega$");
    let empty = Preview::new("").pixels();
    let mut drawn = preview.pixels();
    // Each is rasterized on another thread, which says when it has.
    let waiting = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    for _ in 0..20 {
        if drawn != empty {
            break;
        }
        let _ = waiting.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(5), rendered.changed()).await
        });
        drawn = preview.pixels();
    }
    assert_ne!(drawn, empty);
    let edge = 480 * 4;
    let inked = |x: usize| (0..60).any(|y| drawn[y * edge + x * 4 + 3] != 0);
    let width = preview.blocks()[0].width;
    assert!(
        (0..480)
            .filter(|x| inked(*x))
            .all(|x| x as f32 <= width + 2.0)
    );
}
