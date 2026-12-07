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
        }
    }

    fn send(&mut self, event: Event) {
        let settings = crate::design::markdown_settings(&cosmic::Theme::dark(), 16.0);
        let mut ui = UserInterface::build(
            crate::code_fence::view(&self.items, settings, &self.fences),
            Size::new(480.0, 600.0),
            self.cache.take().expect("a cache between events"),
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
        let settings = crate::design::markdown_settings(&cosmic::Theme::dark(), 16.0);
        let mut ui = UserInterface::build(
            crate::code_fence::view(&self.items, settings, &self.fences),
            Size::new(480.0, 600.0),
            self.cache.take().expect("a cache between events"),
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

    fn command(&mut self, letter: &str) {
        let key = keyboard::Key::Character(letter.into());
        self.send(Event::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::CTRL,
            text: None,
            repeat: false,
        }));
    }

    /// What Ctrl+C copies now, if anything.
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

const ALL: &str = "Docs come first.\n\
/llms-full.txt, expanded /llms.txt — #15481\n\
Expanded /llms.txt and Dataset JSON-LD.";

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
        Some("First block.\nSecond block.")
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
        Some("First block.\nSecond block.")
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
fn tab_never_stops_on_the_preview() {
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
    assert_eq!(stops.0, 0, "nothing on screen would show the focus");
}
