//! Links in rendered Markdown, reached and opened with the keyboard and by
//! assistive technology.
use cosmic::iced::advanced::widget::{Id, Operation, operation};
use cosmic::iced::advanced::{clipboard, mouse};
use cosmic::iced::keyboard::{self, Key, Modifiers, key::Named};
use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
use cosmic::iced::widget::markdown;
use cosmic::iced::{Event, Point, Rectangle, Size, event::Status};
use iced_accessibility::accesskit::{Action, ActionRequest, Node, NodeId, Role, TreeId};

const DOCS: &str = "https://docs.example";
const GUIDE: &str = "https://guide.example";

type Ui<'a> = UserInterface<'a, markdown::Uri, cosmic::Theme, cosmic::Renderer>;

/// Rendered Markdown in a window, as a plan or a comment shows it.
struct Page {
    items: std::sync::Arc<[markdown::Item]>,
    fences: crate::code_fence::Fences,
    renderer: cosmic::Renderer,
    cache: Option<Cache>,
    size: Size,
    opened: Vec<markdown::Uri>,
}

impl Page {
    fn new(source: &str) -> Self {
        Self {
            items: crate::code_fence::parse(source),
            fences: crate::code_fence::Fences::default(),
            renderer: crate::ui_controls::accessibility_probe::headless_renderer(),
            cache: Some(Cache::new()),
            size: Size::new(480.0, 600.0),
            opened: Vec::new(),
        }
    }

    /// The page as the window draws it next, with what it kept from before.
    fn ui<T>(
        &mut self,
        act: impl FnOnce(&mut Ui<'_>, &mut cosmic::Renderer, &mut Vec<markdown::Uri>) -> T,
    ) -> T {
        let settings = crate::design::markdown_settings(&cosmic::Theme::dark(), 16.0);
        let mut ui = UserInterface::build(
            crate::interaction::window_input(
                crate::code_fence::view(&self.items, settings, &self.fences),
                true,
            ),
            self.size,
            self.cache.take().expect("a cache between events"),
            &mut self.renderer,
        );
        let result = act(&mut ui, &mut self.renderer, &mut self.opened);
        self.cache = Some(ui.into_cache());
        result
    }

    /// Sends `event` with the pointer at `at`. Returns whether it was taken.
    fn send(&mut self, event: Event, at: Option<Point>) -> bool {
        let cursor = at.map_or(mouse::Cursor::Unavailable, mouse::Cursor::Available);
        self.ui(|ui, renderer, opened| {
            let (_, taken) = ui.update(&[event], cursor, renderer, &mut clipboard::Null, opened);
            taken.first() == Some(&Status::Captured)
        })
    }

    fn walk(&mut self, mut operation: Box<dyn Operation>) {
        self.ui(|ui, renderer, _| {
            loop {
                ui.operate(renderer, operation.as_mut());
                match operation.finish() {
                    operation::Outcome::Chain(next) => operation = next,
                    _ => break,
                }
            }
        });
    }

    fn tab(&mut self) {
        self.walk(Box::new(operation::focusable::focus_next::<()>()));
    }

    fn shift_tab(&mut self) {
        self.walk(Box::new(operation::focusable::focus_previous::<()>()));
    }

    /// What Tab stops at: its identity, its place and whether it has the
    /// keyboard.
    fn stops(&mut self) -> Vec<(Id, Rectangle, bool)> {
        struct Stops(Vec<(Id, Rectangle, bool)>);
        impl Operation for Stops {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn focusable(
                &mut self,
                id: Option<&Id>,
                bounds: Rectangle,
                state: &mut dyn operation::Focusable,
            ) {
                if state.is_focus_stop() {
                    let id = id.expect("a stop has an identity").clone();
                    self.0.push((id, bounds, state.is_focused()));
                }
            }
        }
        let mut stops = Stops(Vec::new());
        self.ui(|ui, renderer, _| ui.operate(renderer, &mut stops));
        stops.0
    }

    fn focused(&mut self) -> Option<usize> {
        self.stops().iter().position(|(.., focused)| *focused)
    }

    /// The links assistive technology finds.
    fn links(&mut self) -> Vec<(NodeId, Node)> {
        let nodes: Vec<(NodeId, Node)> =
            self.ui(|ui, _, _| ui.a11y_nodes(mouse::Cursor::Unavailable).into());
        nodes
            .into_iter()
            .filter(|(_, node)| node.role() == Role::Link)
            .collect()
    }

    fn asks(&mut self, target: NodeId, action: Action) {
        let request = ActionRequest {
            action,
            target_tree: TreeId::ROOT,
            target_node: target,
            data: None,
        };
        self.send(Event::A11y(Id::from(target.0), request), None);
    }

    fn pixels(&mut self) -> Vec<u8> {
        use cosmic::iced::advanced::renderer::{Headless as _, Style};
        self.ui(|ui, renderer, _| {
            ui.draw(
                renderer,
                &cosmic::Theme::dark(),
                &Style::default(),
                mouse::Cursor::Unavailable,
            );
        });
        self.renderer
            .screenshot(Size::new(480, 600), 1.0, cosmic::iced::Color::TRANSPARENT)
    }
}

fn key(key: Key, modifiers: Modifiers, repeat: bool) -> Event {
    Event::Keyboard(keyboard::Event::KeyPressed {
        modified_key: key.clone(),
        key,
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: keyboard::Location::Standard,
        modifiers,
        text: None,
        repeat,
    })
}

fn enter() -> Event {
    key(Key::Named(Named::Enter), Modifiers::empty(), false)
}

fn space(repeat: bool) -> Event {
    key(Key::Character(" ".into()), Modifiers::empty(), repeat)
}

/// Wherever a link is, Tab comes to it once and in its turn: one of several
/// fonts, one in a table, and one around an image that isn't shown.
#[test]
fn tab_comes_to_every_link_in_reading_order_and_enter_opens_it() {
    let mut page = Page::new(
        "Read [the docs](https://docs.example) and [**all** of `it`](https://all.example).\n\n\
         | Page |\n|---|\n| [Cell](https://cell.example) |\n\n\
         [![Badge](https://img.example/a.png)](https://badge.example)\n",
    );
    let links = [
        DOCS,
        "https://all.example",
        "https://cell.example",
        "https://badge.example",
    ];
    assert_eq!(page.stops().len(), links.len());
    assert_eq!(page.focused(), None);
    for (index, link) in links.iter().enumerate() {
        page.tab();
        assert_eq!(page.focused(), Some(index), "{link}");
        assert!(page.send(enter(), None), "{link}");
        assert_eq!(page.opened.last().map(String::as_str), Some(*link));
        assert_eq!(page.opened.len(), index + 1, "{link}: once");
    }
    page.shift_tab();
    assert_eq!(page.focused(), Some(links.len() - 2));
}

#[test]
fn space_opens_a_link_and_a_key_held_down_or_with_others_does_not() {
    let mut page = Page::new("Read [the docs](https://docs.example) first.");
    assert!(!page.send(enter(), None), "no link has the keyboard");
    page.tab();
    assert!(page.send(space(false), None));
    assert_eq!(page.opened, [DOCS]);

    page.send(space(true), None);
    let held = key(Key::Named(Named::Enter), Modifiers::empty(), true);
    assert!(page.send(held, None), "nothing else hears of it");
    for modifiers in [Modifiers::CTRL, Modifiers::ALT, Modifiers::SHIFT] {
        let chord = key(Key::Named(Named::Enter), modifiers, false);
        assert!(!page.send(chord, None), "{modifiers:?}");
    }
    let escape = key(Key::Named(Named::Escape), Modifiers::empty(), false);
    assert!(
        !page.send(escape, None),
        "Escape is for what the link is in"
    );
    assert_eq!(page.opened, [DOCS], "opened once");
}

#[test]
fn a_ring_shows_the_link_with_the_keyboard_until_a_press_elsewhere() {
    let mut page = Page::new(
        "Read [the docs](https://docs.example) first.\n\nThen [the guide](https://guide.example).",
    );
    let plain = page.pixels();
    page.tab();
    let first = page.pixels();
    assert_ne!(first, plain);
    page.tab();
    let second = page.pixels();
    assert_ne!(second, plain);
    assert_ne!(second, first);
    page.send(
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
        Some(Point::new(470.0, 590.0)),
    );
    assert_eq!(page.focused(), None);
    assert_eq!(page.pixels(), plain);
}

/// A link that wraps is one stop over all its lines, also once the text is
/// given another width.
#[test]
fn a_link_over_several_lines_is_one_stop() {
    let mut page =
        Page::new("Read [a link whose words go on for some way](https://docs.example) first.");
    let one_line = page.stops();
    assert_eq!(one_line.len(), 1);
    page.tab();
    page.size.width = 120.0;
    let wrapped = page.stops();
    assert_eq!(wrapped.len(), 1);
    assert_eq!(wrapped[0].0, one_line[0].0);
    assert!(wrapped[0].2, "it keeps the keyboard");
    assert!(
        wrapped[0].1.height >= 2.0 * one_line[0].1.height,
        "{wrapped:?} {one_line:?}"
    );
}

/// The keyboard stays on a link while the text around it is rewritten, and
/// goes to the one before when it is gone.
#[test]
fn a_link_keeps_its_identity_and_the_keyboard_as_text_changes() {
    let mut page =
        Page::new("[Docs](https://docs.example) and [the guide](https://guide.example).");
    let before = page.stops();
    page.tab();
    page.tab();
    assert_eq!(page.focused(), Some(1));

    page.items = crate::code_fence::parse(
        "Now see [Docs](https://docs.example), **then** [the guide](https://guide.example).",
    );
    let after = page.stops();
    assert_eq!(after.len(), 2);
    for (before, after) in before.iter().zip(&after) {
        assert_eq!(before.0, after.0);
        assert_ne!(before.1, after.1, "the text moved it");
    }
    assert_eq!(page.focused(), Some(1));

    page.items = crate::code_fence::parse("Now see [Docs](https://docs.example).");
    assert_eq!(page.focused(), Some(0));
    page.send(enter(), None);
    assert_eq!(page.opened, [DOCS]);

    // The same words, which lead elsewhere now.
    page.items = crate::code_fence::parse("Now see [Docs](https://guide.example).");
    assert_eq!(page.focused(), Some(0));
    page.send(enter(), None);
    assert_eq!(page.opened, [DOCS, GUIDE]);

    page.items = crate::code_fence::parse("Nothing to see.");
    assert!(page.stops().is_empty());
    assert!(!page.send(enter(), None));
}

/// A reader hears each link once, by all of its words, those in a table too,
/// and moves the keyboard to it or opens it.
#[test]
fn a_reader_hears_each_link_by_name_and_acts_on_it() {
    let mut page = Page::new(
        "Read [**all** of `it`](https://docs.example).\n\n\
         | Page |\n|---|\n| [Cell](https://guide.example) |\n",
    );
    let links = page.links();
    let said: Vec<_> = links
        .iter()
        .map(|(_, node)| (node.label().unwrap(), node.url().unwrap()))
        .collect();
    assert_eq!(said, [("all of it", DOCS), ("Cell", GUIDE)]);
    for (id, node) in &links {
        assert!(node.supports_action(Action::Focus));
        assert!(node.supports_action(Action::Click));
        assert!(node.bounds().is_some());
        assert!(
            page.links().iter().any(|(still, _)| still == id),
            "the next frame has the same link"
        );
    }

    let (docs, guide) = (links[0].0, links[1].0);
    page.asks(docs, Action::Focus);
    assert_eq!(page.focused(), Some(0));
    assert!(page.opened.is_empty());
    page.asks(guide, Action::Click);
    assert_eq!(page.opened, [GUIDE]);
}

/// Text whose links lead nowhere, as in a picture of a page, offers none.
#[test]
fn links_that_open_nothing_are_no_stops() {
    use cosmic::iced::widget::text::Span;
    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let text = super::rich::<markdown::Uri, ()>([Span::new("Docs").link(DOCS.to_owned())]);
    let mut ui: UserInterface<'_, (), cosmic::Theme, cosmic::Renderer> =
        UserInterface::build(text, Size::new(200.0, 100.0), Cache::new(), &mut renderer);
    struct Counted(usize);
    impl Operation for Counted {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn focusable(
            &mut self,
            _id: Option<&Id>,
            _bounds: Rectangle,
            _state: &mut dyn operation::Focusable,
        ) {
            self.0 += 1;
        }
    }
    let mut counted = Counted(0);
    ui.operate(&renderer, &mut counted);
    assert_eq!(counted.0, 0);
    let nodes: Vec<(NodeId, Node)> = ui.a11y_nodes(mouse::Cursor::Unavailable).into();
    assert!(nodes.iter().all(|(_, node)| node.role() != Role::Link));
}
