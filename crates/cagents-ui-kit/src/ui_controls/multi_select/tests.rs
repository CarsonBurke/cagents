use super::*;
use crate::ui_controls::accessibility_probe::{
    headless_renderer,
    iced_accessibility::{
        A11yId,
        accesskit::{Node, NodeId, Role},
    },
};
use cosmic::iced::{
    Event, Point, Rectangle, Size,
    advanced::{clipboard, mouse, widget::operation::Outcome},
    futures::{FutureExt, StreamExt},
    keyboard::{Key, Location, Modifiers, key},
    runtime::{Action, UserInterface, task, user_interface::Cache},
};
use iced::widget::operation;

const WINDOW: Size = Size::new(900.0, 700.0);

/// A window with the control in it, driven as a person drives it: what its
/// actions ask of the keyboard and of the list is done.
struct Window {
    options: Vec<MultiOption<usize>>,
    chosen: Chosen<usize>,
    state: MultiSelectState<usize>,
    /// Where the control's row begins, and how wide it is.
    row: Rectangle,
    footer: bool,
    changes: usize,
    cache: Option<Cache>,
    renderer: cosmic::Renderer,
}

/// What a screen reader reads of one control, in the window.
struct Read {
    id: NodeId,
    node: Node,
}

impl Read {
    fn bounds(&self) -> Rectangle {
        let bounds = self.node.bounds().expect("bounds");
        Rectangle::new(
            Point::new(bounds.x0 as f32, bounds.y0 as f32),
            Size::new(bounds.width() as f32, bounds.height() as f32),
        )
    }
}

fn devices(count: usize) -> Vec<MultiOption<usize>> {
    (0..count)
        .map(|index| MultiOption::new(index, format!("device {index}")).icon(Icon::Server))
        .collect()
}

impl Window {
    fn new(options: Vec<MultiOption<usize>>, chosen: Chosen<usize>) -> Self {
        Self {
            options,
            chosen,
            state: MultiSelectState::default(),
            row: Rectangle::new(Point::new(400.0, 100.0), Size::new(400.0, 28.0)),
            footer: false,
            changes: 0,
            cache: Some(Cache::new()),
            renderer: headless_renderer(),
        }
    }

    fn with<T>(
        &mut self,
        act: impl FnOnce(
            &mut UserInterface<'_, MultiSelectAction<usize>, cosmic::Theme, cosmic::Renderer>,
            &mut cosmic::Renderer,
        ) -> T,
    ) -> T {
        let mut control = multi_select("devices", "Devices", self.options.clone(), &self.chosen)
            .every("Every device", Some(Icon::Grid))
            .placeholder("No devices")
            .search("Find a device");
        if self.footer {
            control = control.footer("What the devices are sent.");
        }
        let row = widget::container(control.view(&self.state))
            .width(self.row.width)
            .align_x(Alignment::End);
        let page = widget::container(widget::column::with_children([
            row.into(),
            // Where Tab goes from the control.
            widget::button::custom(design::body("After"))
                .id(widget::Id::new("after"))
                .on_press(MultiSelectAction(Act::Kept))
                .into(),
        ]))
        .padding(iced::Padding::ZERO.left(self.row.x).top(self.row.y))
        .width(Length::Fill)
        .height(Length::Fill);
        let mut ui = UserInterface::build(
            interaction::notes_input(page),
            WINDOW,
            self.cache.take().expect("cache"),
            &mut self.renderer,
        );
        let done = act(&mut ui, &mut self.renderer);
        self.cache = Some(ui.into_cache());
        done
    }

    fn send(&mut self, event: Event, at: Option<Point>) {
        let cursor = at.map_or(mouse::Cursor::Unavailable, mouse::Cursor::Available);
        let mut actions = Vec::new();
        self.with(|ui, renderer| {
            let _ = ui.update(
                &[event],
                cursor,
                renderer,
                &mut clipboard::Null,
                &mut actions,
            );
        });
        for action in actions {
            let (changed, task) = self.state.update::<()>(action, &mut self.chosen);
            self.changes += usize::from(changed);
            self.run(task);
        }
        // What a task did, such as a scroll, is drawn before the next event.
        self.with(redraw);
    }

    fn run(&mut self, task: iced::Task<()>) {
        let Some(mut stream) = task::into_stream(task) else {
            return;
        };
        while let Some(Some(action)) = stream.next().now_or_never() {
            let Action::Widget(mut asked) = action else {
                continue;
            };
            loop {
                self.with(|ui, renderer| ui.operate(renderer, asked.as_mut()));
                match asked.finish() {
                    Outcome::Chain(next) => asked = next,
                    _ => break,
                }
            }
        }
    }

    fn key_with(&mut self, key: Key, text: Option<&str>, modifiers: Modifiers, repeat: bool) {
        self.send(
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: key.clone(),
                modified_key: key,
                physical_key: key::Physical::Unidentified(key::NativeCode::Unidentified),
                location: Location::Standard,
                modifiers,
                text: text.map(Into::into),
                repeat,
            }),
            None,
        );
    }

    fn key(&mut self, named: key::Named) {
        self.key_with(Key::Named(named), None, Modifiers::empty(), false);
    }

    fn write(&mut self, words: &str) {
        for letter in words.chars() {
            let letter = letter.to_string();
            self.key_with(
                Key::Character(letter.as_str().into()),
                Some(&letter),
                Modifiers::empty(),
                false,
            );
        }
    }

    fn click(&mut self, at: Point) {
        for event in [
            mouse::Event::CursorMoved { position: at },
            mouse::Event::ButtonPressed(mouse::Button::Left),
            mouse::Event::ButtonReleased(mouse::Button::Left),
        ] {
            self.send(Event::Mouse(event), Some(at));
        }
    }

    fn focus(&mut self, name: &'static str) {
        self.run(operation::focus(widget::Id::new(name)));
    }

    /// Opens the list from the keyboard.
    fn open(&mut self) {
        self.focus("devices.value");
        self.key(key::Named::Enter);
        assert!(self.state.is_open(), "Enter on the value opens the list");
    }

    fn read(&mut self) -> Vec<Read> {
        self.with(|ui, renderer| {
            // An open popover is read where it was last laid out.
            redraw(ui, renderer);
            let tree = ui.a11y_nodes(mouse::Cursor::Unavailable);
            tree.root()
                .iter()
                .chain(tree.children())
                .map(|entry| Read {
                    id: entry.id().clone().into(),
                    node: entry.node().clone(),
                })
                .collect()
        })
    }

    fn find(&mut self, id: &'static str) -> Option<Read> {
        let id: NodeId = A11yId::from(listbox::option_id(id)).into();
        self.read().into_iter().find(|read| read.id == id)
    }

    fn get(&mut self, id: &'static str) -> Read {
        self.find(id).unwrap_or_else(|| panic!("no {id}"))
    }

    /// The rows built, by name, and whether each is chosen.
    fn rows(&mut self) -> Vec<(String, bool)> {
        self.read()
            .iter()
            .filter(|read| read.node.role() == Role::ListBoxOption)
            .map(|read| {
                (
                    read.node.label().unwrap_or_default().to_owned(),
                    read.node.is_selected() == Some(true),
                )
            })
            .collect()
    }

    fn ticked(&mut self) -> Vec<String> {
        self.rows()
            .into_iter()
            .filter_map(|(name, on)| on.then_some(name))
            .collect()
    }

    fn popup(&mut self) -> Rectangle {
        let list = self.get("devices.list").bounds();
        match self.find("devices.search") {
            Some(search) => list.union(&search.bounds()),
            None => list,
        }
    }

    fn focused(&mut self, id: &'static str) -> bool {
        let id = widget::Id::new(id);
        let mut found = Focused { id, on: false };
        self.with(|ui, renderer| ui.operate(renderer, &mut found));
        found.on
    }

    fn highlighted(&self) -> Option<&Place<usize>> {
        self.state.open.as_ref()?.highlighted.as_ref()
    }

    fn said(&self) -> &str {
        self.state.said.as_deref().unwrap_or_default()
    }
}

fn redraw(
    ui: &mut UserInterface<'_, MultiSelectAction<usize>, cosmic::Theme, cosmic::Renderer>,
    renderer: &mut cosmic::Renderer,
) {
    let drawn = iced::window::Event::RedrawRequested(std::time::Instant::now());
    let _ = ui.update(
        &[Event::Window(drawn)],
        mouse::Cursor::Unavailable,
        renderer,
        &mut clipboard::Null,
        &mut Vec::new(),
    );
}

struct Focused {
    id: widget::Id,
    on: bool,
}

impl iced::advanced::widget::Operation for Focused {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation)) {
        operate(self);
    }

    fn focusable(
        &mut self,
        id: Option<&widget::Id>,
        _: Rectangle,
        state: &mut dyn iced::advanced::widget::operation::Focusable,
    ) {
        self.on |= id == Some(&self.id) && state.is_focused();
    }
}

fn these<const N: usize>(keys: [usize; N]) -> Chosen<usize> {
    Chosen::These(keys.to_vec())
}

#[test]
fn the_value_says_all_some_or_none_and_its_row_never_grows() {
    let spoken = |chosen, count| {
        let mut window = Window::new(devices(count), chosen);
        let value = window.get("devices.value");
        assert_eq!(value.node.label(), Some("Devices"));
        assert_eq!(value.node.is_expanded(), Some(false));
        assert_eq!(value.bounds().height, design::DENSE_ROW_HEIGHT);
        let row = window.row;
        assert!(value.bounds().x >= row.x, "{:?}", value.bounds());
        assert_eq!(value.bounds().x + value.bounds().width, row.x + row.width);
        value.node.description().unwrap_or_default().to_owned()
    };
    assert_eq!(spoken(Chosen::All, 4), "Every device");
    assert_eq!(spoken(these([]), 4), "No devices");
    assert_eq!(
        spoken(these([2, 0]), 4),
        "2 chosen: device 0, device 2",
        "in the list's order"
    );
    assert_eq!(
        spoken(Chosen::These((0..200).collect()), 200),
        "200 chosen: device 0, device 1, device 2 and 197 more"
    );
    // One that is gone from the list is not counted.
    assert_eq!(spoken(these([1, 99]), 4), "1 chosen: device 1");
}

#[test]
fn an_item_chosen_while_all_is_on_starts_a_choice_of_just_that() {
    let mut options = devices(3);
    options[0] = options[0].clone().fixed();
    let mut window = Window::new(options, Chosen::All);
    window.open();
    assert_eq!(window.ticked(), ["Every device"], "the others show no tick");
    window.key(key::Named::ArrowDown);
    window.key(key::Named::ArrowDown);
    window.key(key::Named::Enter);
    assert_eq!(window.chosen, these([1, 0]), "with the one always chosen");
    assert_eq!(window.ticked(), ["device 0", "device 1"]);
    assert_eq!(window.said(), "device 1 added, 2 chosen");
    assert!(window.state.is_open(), "it stays open while choosing");

    // Every one chosen singly is still a choice of those.
    window.key(key::Named::ArrowDown);
    window.key(key::Named::Enter);
    assert_eq!(window.chosen, these([1, 0, 2]));
    assert_eq!(window.changes, 2);

    window.key(key::Named::Home);
    window.key(key::Named::Enter);
    assert_eq!(window.chosen, Chosen::All);
    assert_eq!(window.said(), "Every device chosen");
}

#[test]
fn one_always_chosen_cannot_be_taken_out() {
    let mut options = devices(2);
    options[0] = options[0].clone().fixed();
    let mut window = Window::new(options, these([1]));
    window.open();
    assert_eq!(window.ticked(), ["device 0", "device 1"]);
    window.key(key::Named::ArrowDown);
    window.key(key::Named::Enter);
    assert_eq!(window.chosen, these([1]));
    assert_eq!(window.changes, 0);
    assert_eq!(window.said(), "device 0 can't be removed");
}

#[test]
fn a_short_list_has_the_keyboard_and_a_longer_one_a_search() {
    let mut window = Window::new(devices(SEEN_WHOLE), these([]));
    window.open();
    assert!(window.find("devices.search").is_none());
    // Letters do nothing, and Space chooses.
    window.write("x");
    window.key(key::Named::End);
    window.write(" ");
    assert_eq!(window.chosen, these([SEEN_WHOLE - 1]));
    window.key(key::Named::Home);
    assert_eq!(window.highlighted(), Some(&Place::Every));
    window.key(key::Named::ArrowUp);
    assert_eq!(window.highlighted(), Some(&Place::Every), "it stops there");
    assert_eq!(
        window.get("devices.list").node.active_descendant(),
        Some(window.get("devices.every").id)
    );

    let mut window = Window::new(devices(SEEN_WHOLE + 1), these([]));
    window.open();
    assert!(window.focused("devices.search"));
}

#[test]
fn typing_leaves_what_matches_and_enter_chooses_it() {
    let mut options = devices(12);
    options.push(MultiOption::new(12, "Studio İstanbul"));
    let mut window = Window::new(options, these([]));
    window.open();
    window.write("dev");
    assert_eq!(window.rows().len().min(3), 3);
    assert_eq!(window.said(), "13 matches", "every device is one");
    window.write("ice 11");
    assert_eq!(window.rows(), [("device 11".to_owned(), false)]);
    assert_eq!(window.said(), "1 match");
    let search = window.get("devices.search");
    assert_eq!(search.node.role(), Role::EditableComboBox);
    assert_eq!(search.node.is_expanded(), Some(true));
    assert_eq!(
        search.node.active_descendant(),
        Some(window.get("devices.option.11").id)
    );
    window.key(key::Named::Enter);
    assert_eq!(window.chosen, these([11]));
    assert_eq!(window.said(), "device 11 added, 1 chosen");
    // The next words typed take the place of those.
    window.write("zzz");
    assert_eq!(window.state.open.as_ref().unwrap().query, "zzz");
    assert!(window.rows().is_empty());
    assert_eq!(window.said(), NO_MATCHES);
    window.key(key::Named::Enter);
    assert_eq!(window.chosen, these([11]));
}

#[test]
fn a_match_is_found_in_the_name_as_it_is_written() {
    assert_eq!(matching("Media-Box", "box"), Some(6..9));
    assert_eq!(matching("media-box", "x-box"), None);
    // Its lowercase is longer than itself.
    let name = "Studio İstanbul";
    let found = matching(name, "stanbul").unwrap();
    assert_eq!(&name[found], "stanbul");
}

#[test]
fn escape_keeps_the_choice_and_gives_the_keyboard_back() {
    for count in [3, 12] {
        let mut window = Window::new(devices(count), these([]));
        window.open();
        window.key(key::Named::ArrowDown);
        window.key(key::Named::Enter);
        window.key(key::Named::Escape);
        assert!(!window.state.is_open());
        assert_eq!(window.chosen, these([0]));
        assert!(window.focused("devices.value"));
    }
}

#[test]
fn tab_leaves_the_control() {
    for count in [3, 12] {
        let mut window = Window::new(devices(count), these([]));
        window.open();
        window.key(key::Named::Tab);
        assert!(!window.state.is_open());
        assert!(window.focused("after"), "{count} options");
    }
}

#[test]
fn a_held_enter_does_not_undo_what_it_chose() {
    let mut window = Window::new(devices(3), these([]));
    window.open();
    window.key_with(
        Key::Named(key::Named::Enter),
        None,
        Modifiers::empty(),
        true,
    );
    assert!(window.state.is_open());
    assert_eq!(window.chosen, these([]));
}

#[test]
fn a_click_chooses_a_row_and_one_outside_closes() {
    for count in [3, 12] {
        let mut window = Window::new(devices(count), these([]));
        let value = window.get("devices.value").bounds().center();
        window.click(value);
        assert!(window.state.is_open());
        let row = window.get("devices.option.1").bounds().center();
        window.click(row);
        assert_eq!(window.chosen, these([1]));
        assert!(window.state.is_open());
        assert_eq!(window.focused("devices.search"), count > SEEN_WHOLE);
        assert_eq!(window.highlighted(), Some(&Place::One(1)));
        window.click(Point::new(20.0, 680.0));
        assert!(!window.state.is_open());

        window.click(value);
        window.click(value);
        assert!(!window.state.is_open(), "a press of the value closes it");
    }
}

#[test]
fn it_opens_under_the_value_at_its_right_and_above_where_there_is_no_room() {
    for count in [3, 12] {
        let mut window = Window::new(devices(count), these([1]));
        window.footer = true;
        window.open();
        let (value, popup) = (window.get("devices.value").bounds(), window.popup());
        assert!(popup.y >= value.y + value.height, "{popup:?} {value:?}");
        let end = popup.x + popup.width + design::BORDER_WIDTH;
        assert!(
            (end - (value.x + value.width)).abs() <= design::list::GUTTER,
            "{popup:?}"
        );

        let mut window = Window::new(devices(count), these([1]));
        window.footer = true;
        window.row.y = WINDOW.height - 60.0;
        window.open();
        let value = window.get("devices.value").bounds();
        let popup = window.popup();
        assert!(popup.y + popup.height <= value.y, "{popup:?} {value:?}");
        assert!(popup.y >= 0.0);
        if count > SEEN_WHOLE {
            // A search that shortens it doesn't send it to the other side.
            window.write("device 11");
            let popup = window.popup();
            assert!(popup.y + popup.height <= value.y, "{popup:?} {value:?}");
        }
    }
}

#[test]
fn a_long_list_builds_the_rows_in_view_and_shows_the_one_it_steps_to() {
    let mut window = Window::new(devices(200), these([]));
    window.open();
    assert!(window.rows().len() < 40, "{} rows", window.rows().len());
    window.key(key::Named::PageDown);
    window.key(key::Named::ArrowDown);
    window.key_with(Key::Named(key::Named::End), None, Modifiers::CTRL, false);
    for _ in 0..200 {
        window.key(key::Named::ArrowDown);
    }
    assert_eq!(window.highlighted(), Some(&Place::One(199)));
    assert!(window.rows().len() < 40, "{} rows", window.rows().len());
    let (row, list) = (
        window.get("devices.option.199").bounds(),
        window.get("devices.list").bounds(),
    );
    assert!(
        row.y + row.height <= list.y + list.height,
        "{row:?} {list:?}"
    );
}

/// No accent is drawn around the value, wherever the keyboard is.
#[test]
fn the_value_has_no_outline_at_rest_or_open() {
    use widget::button::Catalog;
    let theme = cosmic::Theme::dark();
    let accent = design::accent_color(&theme);
    for (open, focused) in [(false, false), (false, true), (true, false), (true, true)] {
        let style = theme.active(focused, false, &value_class(open));
        assert_ne!(style.border_color, accent);
        assert_eq!(style.outline_width, 0.0);
        assert_eq!(
            style.background.is_some(),
            open || focused,
            "open {open}, focused {focused}"
        );
    }
}
