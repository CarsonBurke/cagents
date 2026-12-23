use super::*;
use crate::ui_controls::{accessibility_probe::headless_renderer, field};
use cosmic::iced::{
    Vector,
    advanced::{clipboard, widget::operation},
    window,
};
use iced_accessibility::accesskit::{NodeId, TreeId};
use std::time::{Duration, Instant};

const WINDOW: Size = Size::new(400.0, 200.0);

/// One checkbox in a window, driven as the runtime drives it. Its messages say
/// whether a press leaves it checked.
struct Bench {
    element: Element<'static, bool>,
    tree: Tree,
    node: layout::Node,
    renderer: Renderer,
    cursor: mouse::Cursor,
}

/// What came of an event.
#[derive(Debug, PartialEq, Eq)]
struct Sent {
    toggled: Vec<bool>,
    captured: bool,
}

const IGNORED: Sent = Sent {
    toggled: Vec::new(),
    captured: false,
};

impl Bench {
    fn new(checkbox: Checkbox<'static, bool>) -> Self {
        let mut element = Element::from(checkbox);
        let renderer = headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, WINDOW),
        );
        Self {
            element,
            tree,
            node,
            renderer,
            cursor: mouse::Cursor::Unavailable,
        }
    }

    /// The view is built again with `checkbox`.
    fn rebuild(&mut self, checkbox: Checkbox<'static, bool>) {
        self.element = checkbox.into();
        self.tree.diff(self.element.as_widget_mut());
        self.node = self.element.as_widget_mut().layout(
            &mut self.tree,
            &self.renderer,
            &layout::Limits::new(Size::ZERO, WINDOW),
        );
    }

    fn send(&mut self, event: Event) -> Sent {
        let mut toggled = Vec::new();
        let mut shell = Shell::new(&mut toggled);
        self.element.as_widget_mut().update(
            &mut self.tree,
            &event,
            Layout::new(&self.node),
            self.cursor,
            &self.renderer,
            &mut clipboard::Null,
            &mut shell,
            &Rectangle::with_size(WINDOW),
        );
        let captured = shell.is_event_captured();
        Sent { toggled, captured }
    }

    fn point(&mut self, at: Point) {
        self.cursor = mouse::Cursor::Available(at);
        self.send(Event::Mouse(mouse::Event::CursorMoved { position: at }));
    }

    /// Presses at `from` and lets go at `to`.
    fn drag(&mut self, from: Point, to: Point) -> Sent {
        self.point(from);
        let pressed = self.send(Event::Mouse(mouse::Event::ButtonPressed(
            mouse::Button::Left,
        )));
        assert!(pressed.toggled.is_empty(), "a press waits to be let go");
        self.point(to);
        self.send(Event::Mouse(mouse::Event::ButtonReleased(
            mouse::Button::Left,
        )))
    }

    fn key(&mut self, key: keyboard::Key, modifiers: keyboard::Modifiers, repeat: bool) -> Sent {
        use keyboard::key::{NativeCode, Physical};
        self.send(Event::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: Physical::Unidentified(NativeCode::Unidentified),
            location: keyboard::Location::Standard,
            modifiers,
            text: None,
            repeat,
        }))
    }

    fn operate(&mut self, operation: &mut dyn Operation) {
        self.element.as_widget_mut().operate(
            &mut self.tree,
            Layout::new(&self.node),
            &self.renderer,
            operation,
        );
    }

    fn focus(&mut self, id: &Id) {
        self.operate(&mut operation::focusable::focus::<()>(id.clone()));
    }

    fn focused(&self) -> bool {
        self.tree.state.downcast_ref::<State>().focus.held()
    }

    /// Where the pointer is, as the next frame is drawn.
    fn pointer(&mut self) -> Pointer {
        self.send(Event::Window(
            window::Event::RedrawRequested(Instant::now()),
        ));
        let state = self.tree.state.downcast_ref::<State>();
        state.motion.drawn().expect("it was drawn").pointer
    }

    /// What assistive technology is told.
    fn announced(&self) -> Node {
        let tree =
            self.element
                .as_widget()
                .a11y_nodes(Layout::new(&self.node), &self.tree, self.cursor);
        assert_eq!(
            (tree.root().len(), tree.children().len()),
            (1, 0),
            "a checkbox is one node, which a tooltip reads whether it's disabled from"
        );
        tree.root()[0].node().clone()
    }

    /// Assistive technology presses the control `id`.
    fn assist(&mut self, id: &Id) -> Sent {
        self.send(Event::A11y(
            id.clone(),
            ActionRequest {
                action: Action::Click,
                target_tree: TreeId::ROOT,
                target_node: NodeId(0),
                data: None,
            },
        ))
    }

    fn center(&self) -> Point {
        self.node.bounds().center()
    }
}

/// A checkbox whose press sends whether it leaves it checked.
fn checkbox(state: impl Into<CheckState>) -> Checkbox<'static, bool> {
    field::checkbox(state).on_toggle(|checked| checked)
}

fn space() -> keyboard::Key {
    keyboard::Key::Character(" ".into())
}

fn enter() -> keyboard::Key {
    keyboard::Key::Named(keyboard::key::Named::Enter)
}

const PLAIN: keyboard::Modifiers = keyboard::Modifiers::empty();

#[test]
fn a_press_toggles_where_it_is_let_go_on_the_tile_or_the_words() {
    for (state, checks) in [
        (CheckState::Unchecked, true),
        (CheckState::Mixed, true),
        (CheckState::Checked, false),
    ] {
        let mut bench = Bench::new(checkbox(state).label("Create as a draft"));
        let bounds = bench.node.bounds();
        let (tile, words) = (Point::new(2.0, 9.0), Point::new(bounds.width - 2.0, 9.0));
        let outside = Point::new(bounds.width + 20.0, 9.0);
        let toggled = Sent {
            toggled: vec![checks],
            captured: true,
        };
        assert_eq!(bench.drag(tile, tile), toggled);
        assert_eq!(bench.drag(words, tile), toggled);
        let dragged = bench.drag(tile, outside);
        assert!(
            dragged.toggled.is_empty(),
            "a press dragged away changes nothing"
        );
        assert_eq!(bench.drag(outside, tile), IGNORED);
    }
}

#[test]
fn a_tap_toggles_and_one_the_system_takes_back_does_not() {
    let mut bench = Bench::new(checkbox(false));
    let (id, position) = (touch::Finger(1), bench.center());
    bench.cursor = mouse::Cursor::Available(position);
    let pressed = || Event::Touch(touch::Event::FingerPressed { id, position });
    let lifted = || Event::Touch(touch::Event::FingerLifted { id, position });
    assert!(bench.send(pressed()).captured);
    assert_eq!(bench.pointer(), Pointer::Down);
    assert_eq!(bench.send(lifted()).toggled, [true]);
    assert_eq!(
        bench.pointer(),
        Pointer::Away,
        "a lifted finger hovers nothing"
    );
    bench.point(position);
    assert_eq!(bench.pointer(), Pointer::Over, "the mouse does");
    bench.send(pressed());
    bench.send(Event::Touch(touch::Event::FingerLost { id, position }));
    assert_eq!(bench.send(lifted()), IGNORED);
}

#[test]
fn space_and_enter_toggle_once_however_long_they_are_held() {
    let id = Id::new("bench.checkbox");
    for (key, name) in [(space(), "Space"), (enter(), "Enter")] {
        let mut bench = Bench::new(checkbox(false).id(id.clone()));
        assert_eq!(
            bench.key(key.clone(), PLAIN, false),
            IGNORED,
            "{name} is for the control the keyboard is on"
        );
        bench.focus(&id);
        assert_eq!(
            bench.key(key.clone(), PLAIN, false),
            Sent {
                toggled: vec![true],
                captured: true
            },
            "{name}"
        );
        assert_eq!(
            bench.key(key.clone(), PLAIN, true),
            Sent {
                toggled: vec![],
                captured: true
            },
            "{name} held down"
        );
        assert_eq!(
            bench.key(key, keyboard::Modifiers::CTRL, false),
            IGNORED,
            "Ctrl+{name} is a chord of what it is in"
        );
    }
}

#[test]
fn what_cannot_be_changed_takes_no_press_or_key() {
    let id = Id::new("bench.checkbox");
    for (fixed, focusable) in [
        (field::checkbox(true).label("Disabled"), true),
        (checkbox(true).label("Read only").read_only(), false),
    ] {
        let mut bench = Bench::new(fixed.id(id.clone()));
        let center = bench.center();
        assert_eq!(
            bench.drag(center, center),
            IGNORED,
            "what is under it gets the press"
        );
        bench.focus(&id);
        assert_eq!(bench.focused(), focusable);
        assert_eq!(bench.key(space(), PLAIN, false), IGNORED);
        assert!(bench.assist(&id).toggled.is_empty());
    }
}

#[test]
fn assistive_technology_hears_the_state_and_can_change_it() {
    for (state, toggled) in [
        (CheckState::Unchecked, Toggled::False),
        (CheckState::Mixed, Toggled::Mixed),
        (CheckState::Checked, Toggled::True),
    ] {
        let id = Id::new("bench.checkbox");
        let mut bench = Bench::new(
            checkbox(state)
                .id(id.clone())
                .label("Amend")
                .description("Rewrites the last commit"),
        );
        let node = bench.announced();
        assert_eq!(node.role(), Role::CheckBox);
        assert_eq!(node.toggled(), Some(toggled));
        assert_eq!(node.label(), Some("Amend"));
        assert_eq!(node.description(), Some("Rewrites the last commit"));
        assert!(node.supports_action(Action::Focus) && node.supports_action(Action::Click));
        assert!(!node.is_disabled() && !node.is_read_only());
        assert_eq!(
            bench.assist(&id),
            Sent {
                toggled: vec![state != CheckState::Checked],
                captured: true
            }
        );
        assert_eq!(bench.assist(&Id::unique()), IGNORED);
    }

    let node = Bench::new(checkbox(true).label("Amend").name("Amend the commit")).announced();
    assert_eq!(node.label(), Some("Amend the commit"), "a name says more");

    let node = Bench::new(field::checkbox(true).label("Amend")).announced();
    assert_eq!(node.toggled(), Some(Toggled::True));
    assert!(node.is_disabled() && !node.supports_action(Action::Click));

    let node = Bench::new(field::checkbox(true).read_only()).announced();
    assert!(node.is_read_only() && !node.is_disabled());
}

#[test]
fn its_place_is_announced_where_it_is_scrolled_to() {
    let bench = Bench::new(checkbox(false));
    let shift = Vector::new(3.0, 12.0);
    let tree = bench.element.as_widget().a11y_nodes(
        Layout::new(&bench.node).with_virtual_offset(shift),
        &bench.tree,
        mouse::Cursor::Unavailable,
    );
    let bounds = tree.root()[0].node().bounds().unwrap();
    assert_eq!((bounds.x0, bounds.y0), (-3.0, -12.0));
}

#[test]
fn the_keyboard_passes_over_a_disabled_one_but_is_not_lost_with_it() {
    let id = Id::new("bench.checkbox");
    let ready = || checkbox(false).label("Amend").id(id.clone());
    let mut bench = Bench::new(ready());
    let mut stops = Stops::default();
    bench.operate(&mut stops);
    assert_eq!(stops.0, [true]);
    bench.focus(&id);
    bench.rebuild(ready().on_press_maybe(None));
    let mut stops = Stops::default();
    bench.operate(&mut stops);
    assert_eq!(stops.0, [false], "Tab doesn't stop on it");
    assert!(bench.focused(), "disabled for a moment, it is still there");
    bench.rebuild(ready());
    assert_eq!(bench.key(space(), PLAIN, false).toggled, [true]);
    // The ring is the keyboard's: a press anywhere puts it away.
    bench.point(Point::new(300.0, 150.0));
    bench.send(Event::Mouse(mouse::Event::ButtonPressed(
        mouse::Button::Left,
    )));
    assert!(!bench.focused());
}

/// Whether each control met is a Tab stop.
#[derive(Default)]
struct Stops(Vec<bool>);

impl Operation for Stops {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }

    fn focusable(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn Focusable) {
        self.0.push(state.is_focus_stop());
    }
}

#[test]
fn the_tile_sits_on_the_first_line_and_alone_is_a_target_to_hit() {
    let line = design::LINE_BODY;
    let one = Bench::new(checkbox(false).label("Amend"));
    assert_eq!(one.node.size().height, line);
    let wrapped = Bench::new(
        checkbox(false)
            .label("Remember this choice for every candidate in the project")
            .width(150.0),
    );
    assert!(wrapped.node.size().height >= 2.0 * line, "it wraps");
    let unbroken = "a_branch_named_without_a_place_to_break".repeat(3);
    let broken = Bench::new(checkbox(false).label(unbroken).break_words().width(150.0));
    assert!(
        broken.node.size().height >= 2.0 * line,
        "a word too long for a line is broken rather than cut off"
    );
    for bench in [&one, &wrapped, &broken] {
        let [tile, words] = bench.node.children() else {
            panic!("a tile and its words");
        };
        assert_eq!(tile.bounds().center_y(), line / 2.0);
        assert_eq!(tile.size(), Size::new(tile::SIZE, tile::SIZE));
        assert_eq!(words.bounds().x, tile::SIZE + space::S);
        assert_eq!(words.bounds().y, 0.0);
    }

    let alone = Bench::new(checkbox(false));
    let target = Size::new(design::PRIMARY_CONTROL_SIZE, design::PRIMARY_CONTROL_SIZE);
    assert_eq!(alone.node.size(), target);
    assert_eq!(alone.node.children()[0].bounds().center(), alone.center());

    let mark = Bench::new(checkbox(true).read_only());
    assert_eq!(
        mark.node.size(),
        Size::new(tile::SIZE, tile::SIZE),
        "one that can't be pressed takes no more room than it is drawn in"
    );
}

#[test]
fn a_frame_is_asked_for_only_while_something_changes() {
    let mut bench = Bench::new(checkbox(false));
    let start = Instant::now();
    let asks = |bench: &mut Bench, event: Event| {
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        bench.element.as_widget_mut().update(
            &mut bench.tree,
            &event,
            Layout::new(&bench.node),
            bench.cursor,
            &bench.renderer,
            &mut clipboard::Null,
            &mut shell,
            &Rectangle::with_size(WINDOW),
        );
        shell.redraw_request() == window::RedrawRequest::NextFrame
    };
    let frame = || Event::Window(window::Event::RedrawRequested(start));
    let moved = |position| Event::Mouse(mouse::Event::CursorMoved { position });
    assert!(!asks(&mut bench, frame()), "at rest it is drawn once");
    let away = Point::new(300.0, 150.0);
    bench.cursor = mouse::Cursor::Available(away);
    assert!(!asks(&mut bench, moved(away)));
    let center = bench.center();
    bench.cursor = mouse::Cursor::Available(center);
    assert!(asks(&mut bench, moved(center)), "the pointer reached it");
    let frame = |after| Event::Window(window::Event::RedrawRequested(start + after));
    let shown = 2 * crate::interaction::HOVER_DURATION;
    assert_eq!(
        asks(&mut bench, frame(Duration::ZERO)),
        !cosmic::iced::core::animation::reduced_motion(),
        "its mark comes up"
    );
    assert!(!asks(&mut bench, frame(shown)), "and is up");
    assert!(!asks(&mut bench, frame(shown)));
}
