//! What becomes of a pane's widget state when another strip is shown.

use super::*;
use crate::ui_controls::accessibility_probe::headless_renderer;
use crate::workspace::{CardWidth, READABLE_PANE_WIDTH, WorkspaceCard};
use cosmic::iced::advanced::widget::operation::Focusable;
use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
use cosmic::iced::touch;

/// The window, which has room for one pane.
const SIZE: Size = Size::new(READABLE_PANE_WIDTH, 300.0);

/// A pane's only widget, named like a chat's transcript.
struct Probe(CardId);

/// What a [`Probe`] heard last, in the widget tree numbered `tree`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Heard {
    card: CardId,
    tree: u32,
    focused: bool,
    hovered: bool,
    held: bool,
    menu: bool,
    modifiers: keyboard::Modifiers,
}

impl Heard {
    fn nothing(card: CardId, tree: u32) -> Self {
        Self {
            card,
            tree,
            focused: false,
            hovered: false,
            held: false,
            menu: false,
            modifiers: keyboard::Modifiers::empty(),
        }
    }
}

impl Focusable for Heard {
    fn is_focused(&self) -> bool {
        self.focused
    }

    fn focus(&mut self) {
        self.focused = true;
    }

    fn unfocus(&mut self) {
        self.focused = false;
    }
}

impl Widget<(), Theme, Renderer> for Probe {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<Heard>()
    }

    fn id(&self) -> Option<widget::Id> {
        Some(widget::Id::new(format!("probe-{}", self.0)))
    }

    fn state(&self) -> tree::State {
        thread_local! { static TREES: Cell<u32> = const { Cell::new(0) }; }
        TREES.set(TREES.get() + 1);
        tree::State::new(Heard::nothing(self.0, TREES.get()))
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }

    fn layout(&mut self, _: &mut Tree, _: &Renderer, limits: &layout::Limits) -> layout::Node {
        layout::Node::new(limits.max())
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        _: &Renderer,
        operation: &mut dyn Operation,
    ) {
        let heard = tree.state.downcast_mut::<Heard>();
        operation.focusable(None, layout.bounds(), heard);
        operation.custom(None, layout.bounds(), heard);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _: &Renderer,
        _: &mut dyn Clipboard,
        _: &mut Shell<'_, ()>,
        _: &Rectangle,
    ) {
        let heard = tree.state.downcast_mut::<Heard>();
        let over = cursor.is_over(layout.bounds());
        match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                heard.focused = over;
                heard.held = over;
            }
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => heard.held = false,
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)) => heard.menu = over,
            Event::Mouse(_) => heard.hovered = over,
            Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) => {
                heard.modifiers = *modifiers;
            }
            _ => {}
        }
    }

    fn draw(
        &self,
        _: &Tree,
        _: &mut Renderer,
        _: &Theme,
        _: &renderer::Style,
        _: Layout<'_>,
        _: mouse::Cursor,
        _: &Rectangle,
    ) {
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        _: Layout<'a>,
        _: &Renderer,
        _: &Rectangle,
        _: Vector,
    ) -> Option<overlay::Element<'a, (), Theme, Renderer>> {
        let Heard { hovered, menu, .. } = tree.state.downcast_mut::<Heard>();
        let mut open = Vec::new();
        if *hovered {
            open.push(overlay::Element::new(Box::new(Over::Hint)));
        }
        if *menu {
            open.push(overlay::Element::new(Box::new(Over::Menu(menu))));
        }
        (!open.is_empty()).then(|| overlay::Group::with_children(open).overlay())
    }
}

/// What a [`Probe`] shows over itself.
enum Over<'a> {
    /// There with the pointer.
    Hint,
    /// There until Escape. Every key and button is its own.
    Menu(&'a mut bool),
}

impl overlay::Overlay<(), Theme, Renderer> for Over<'_> {
    fn layout(&mut self, _: &Renderer, _: Size) -> layout::Node {
        layout::Node::new(Size::ZERO)
    }

    fn draw(
        &self,
        _: &mut Renderer,
        _: &Theme,
        _: &renderer::Style,
        _: Layout<'_>,
        _: mouse::Cursor,
    ) {
    }

    fn update(
        &mut self,
        event: &Event,
        _: Layout<'_>,
        _: mouse::Cursor,
        _: &Renderer,
        _: &mut dyn Clipboard,
        shell: &mut Shell<'_, ()>,
    ) {
        let Self::Menu(open) = self else {
            return;
        };
        match event {
            Event::Keyboard(keyboard::Event::KeyPressed { .. }) => **open = false,
            Event::Mouse(mouse::Event::ButtonReleased(_)) => {}
            _ => return,
        }
        shell.capture_event();
    }

    fn is_passing(&self) -> bool {
        matches!(self, Self::Hint)
    }
}

/// Reads what every mounted pane heard.
struct Read(HashMap<CardId, Heard>);

impl Operation for Read {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }

    fn custom(&mut self, _: Option<&widget::Id>, _: Rectangle, state: &mut dyn std::any::Any) {
        if let Some(heard) = state.downcast_ref::<Heard>() {
            self.0.insert(heard.card, *heard);
        }
    }
}

/// A channel: panes as wide as the window beside each other.
struct Channel {
    name: &'static str,
    panes: Workspace,
}

impl Channel {
    fn new(name: &'static str, cards: &[CardId]) -> Self {
        let mut panes = Workspace::default();
        panes.resize_viewport(SIZE.width);
        for (index, card) in cards.iter().enumerate() {
            panes
                .add_card(
                    WorkspaceCard::new(*card, "Pane", CardWidth::Fixed(SIZE.width)).unwrap(),
                    index,
                    index == 0,
                )
                .unwrap();
        }
        Self { name, panes }
    }

    /// Moves the camera to the pane at `index`.
    fn scroll_to(&mut self, index: u8) {
        self.panes
            .native_scroll(f32::from(index) * SIZE.width, SIZE.width);
    }
}

/// A window that shows one channel after another, each under a name of its
/// own, for an owner that wants every pane kept but those it `let_go` of.
struct Window {
    renderer: Renderer,
    shortcuts: KeyboardShortcuts,
    cache: Cache,
    input: InputTrace,
    let_go: HashSet<CardId>,
}

impl Window {
    fn new() -> Self {
        Self {
            renderer: headless_renderer(),
            shortcuts: KeyboardShortcuts::default(),
            cache: Cache::new(),
            input: InputTrace::default(),
            let_go: HashSet::new(),
        }
    }

    /// Shows `channel`, and returns what its mounted panes heard.
    fn show(&mut self, channel: &Channel) -> HashMap<CardId, Heard> {
        self.tell(channel, &[])
    }

    /// Shows `channel` while `events` arrive.
    fn tell(&mut self, channel: &Channel, events: &[Event]) -> HashMap<CardId, Heard> {
        let let_go = &self.let_go;
        let input = &self.input;
        let strip = view(
            &channel.panes,
            &self.shortcuts,
            FocusedPane::Other,
            false,
            input,
            SIZE.width,
            widget::Id::new(channel.name),
            |context| CardElement::Live(Element::new(Probe(context.id))),
            card_widget_id,
            Events {
                viewport: |_| (),
                reads_on_scroll: |_| false,
                rests_on: None,
                withheld: ShortcutSet::EMPTY,
                keeps: |id| !let_go.contains(&id),
            },
        );
        let mut interface = UserInterface::build(
            crate::input_trace::observe(strip, input),
            SIZE,
            mem::take(&mut self.cache),
            &mut self.renderer,
        );
        let _ = interface.update(
            events,
            mouse::Cursor::Unavailable,
            &mut self.renderer,
            &mut clipboard::Null,
            &mut Vec::new(),
        );
        let mut read = Read(HashMap::new());
        interface.operate(&self.renderer, &mut read);
        self.cache = interface.into_cache();
        read.0
    }
}

/// The pointer moves over the pane in view.
fn moved() -> Event {
    Event::Mouse(mouse::Event::CursorMoved {
        position: Rectangle::with_size(SIZE).center(),
    })
}

fn pressed(button: mouse::Button) -> Event {
    Event::Mouse(mouse::Event::ButtonPressed(button))
}

fn released(button: mouse::Button) -> Event {
    Event::Mouse(mouse::Event::ButtonReleased(button))
}

fn escape() -> Event {
    let key = keyboard::Key::Named(keyboard::key::Named::Escape);
    Event::Keyboard(keyboard::Event::KeyPressed {
        key: key.clone(),
        modified_key: key,
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
        text: None,
        repeat: false,
    })
}

/// Clicks the pane in view and holds Ctrl down.
fn used() -> [Event; 4] {
    [
        moved(),
        pressed(mouse::Button::Left),
        released(mouse::Button::Left),
        Event::Keyboard(keyboard::Event::ModifiersChanged(keyboard::Modifiers::CTRL)),
    ]
}

/// What a pane heard after [`used`].
fn in_use(card: CardId, tree: u32) -> Heard {
    Heard {
        focused: true,
        hovered: true,
        modifiers: keyboard::Modifiers::CTRL,
        ..Heard::nothing(card, tree)
    }
}

#[test]
fn a_pane_shown_again_has_its_state_but_nothing_it_was_doing() {
    let [chat, other] = [CardId::new(), CardId::new()];
    let (first, second) = (
        Channel::new("first", &[chat]),
        Channel::new("second", &[other]),
    );
    let mut window = Window::new();
    let tree = window.show(&first)[&chat].tree;
    assert_eq!(window.tell(&first, &used())[&chat], in_use(chat, tree));

    let elsewhere = window.show(&second)[&other];
    assert_ne!(elsewhere.tree, tree);
    // Its keys and its pointer were released while it was away.
    assert_eq!(window.show(&first)[&chat], Heard::nothing(chat, tree));
    assert_eq!(window.show(&second)[&other], elsewhere);
}

#[test]
fn a_pane_the_owner_lets_go_of_starts_afresh() {
    let [chat, other] = [CardId::new(), CardId::new()];
    let (first, second) = (
        Channel::new("first", &[chat]),
        Channel::new("second", &[other]),
    );
    let mut window = Window::new();
    let tree = window.show(&first)[&chat].tree;
    window.show(&second);
    window.let_go.insert(chat);
    window.show(&second);
    window.let_go.clear();
    assert_ne!(window.show(&first)[&chat].tree, tree);
}

#[test]
fn a_pane_that_both_strips_show_notices_nothing() {
    let [chat, other] = [CardId::new(), CardId::new()];
    let (first, second) = (
        Channel::new("first", &[chat]),
        Channel::new("second", &[chat, other]),
    );
    let mut window = Window::new();
    // It needn't be kept, since it is never away.
    window.let_go.insert(chat);
    let before = window.tell(&first, &used())[&chat];
    assert_eq!(before, in_use(chat, before.tree));
    assert_eq!(window.show(&second)[&chat], before);
    assert_eq!(window.show(&first)[&chat], before);
}

#[test]
fn a_pane_left_with_a_button_down_starts_afresh() {
    let [chat, other] = [CardId::new(), CardId::new()];
    let (first, second) = (
        Channel::new("first", &[chat]),
        Channel::new("second", &[other]),
    );
    let mut window = Window::new();
    let before = window.tell(&first, &[moved(), pressed(mouse::Button::Left)])[&chat];
    window.tell(&second, &[released(mouse::Button::Left)]);
    let after = window.show(&first)[&chat];
    assert_ne!(after.tree, before.tree);

    // The button is up again, so the next time it stays.
    window.show(&second);
    assert_eq!(window.show(&first)[&chat], after);
}

#[test]
fn a_touch_that_ends_elsewhere_does_not_leave_a_pane_pressed() {
    let [chat, other] = [CardId::new(), CardId::new()];
    let first = Channel::new("first", &[chat]);
    let second = Channel::new("second", &[other]);
    let mut window = Window::new();
    let position = Rectangle::with_size(SIZE).center();
    let down = |id| Event::Touch(touch::Event::FingerPressed { id, position });
    let [one, two] = [touch::Finger(1), touch::Finger(2)];
    let lift = Event::Touch(touch::Event::FingerLifted { id: one, position });
    let lost = Event::Touch(touch::Event::FingerLost { id: two, position });
    let before = window.tell(&first, &[moved(), down(one), down(two), lift])[&chat];
    window.tell(&second, &[lost]);
    let after = window.show(&first)[&chat];
    assert_ne!(after.tree, before.tree);

    window.show(&second);
    assert_eq!(window.show(&first)[&chat], after);
}

#[test]
fn a_button_let_go_over_a_menu_is_up_again() {
    let [chat, other] = [CardId::new(), CardId::new()];
    let (first, second) = (
        Channel::new("first", &[chat]),
        Channel::new("second", &[other]),
    );
    let mut window = Window::new();
    let [left, right] = [mouse::Button::Left, mouse::Button::Right];
    let before = window.tell(&first, &[moved(), pressed(left), pressed(right)])[&chat];
    assert!(before.held && before.menu);
    // None of it reaches the strip.
    let let_go = [released(left), released(right), escape()];
    let closed = window.tell(&first, &let_go)[&chat];
    assert!(closed.held && !closed.menu);
    window.show(&second);
    assert_eq!(
        window.show(&first)[&chat],
        Heard::nothing(chat, before.tree)
    );
}

#[test]
fn a_pane_left_with_a_menu_open_starts_afresh() {
    let [chat, other] = [CardId::new(), CardId::new()];
    let (first, second) = (
        Channel::new("first", &[chat]),
        Channel::new("second", &[chat, other]),
    );
    let mut window = Window::new();
    let right_click = [
        moved(),
        pressed(mouse::Button::Right),
        released(mouse::Button::Right),
    ];
    let before = window.tell(&first, &right_click)[&chat];
    assert!(before.menu);
    // Even in a strip that shows the pane too, which may have it elsewhere.
    let after = window.show(&second)[&chat];
    assert_eq!(after, Heard::nothing(chat, after.tree));
    assert_ne!(after.tree, before.tree);
}

#[test]
fn a_pane_scrolled_away_with_a_menu_or_press_does_not_bring_it_back() {
    let cards: [CardId; 4] = std::array::from_fn(|_| CardId::new());
    let chat = cards[0];
    let menu = [
        moved(),
        pressed(mouse::Button::Right),
        released(mouse::Button::Right),
    ];
    let held = [moved(), pressed(mouse::Button::Left)];
    for events in [menu.as_slice(), held.as_slice()] {
        let mut first = Channel::new("first", &cards);
        let second = Channel::new("second", &[CardId::new()]);
        let mut window = Window::new();
        let before = window.tell(&first, events)[&chat];
        assert!(before.menu || before.focused);
        first.scroll_to(3);
        assert!(!window.show(&first).contains_key(&chat));
        window.tell(&second, &[released(mouse::Button::Left)]);
        first.scroll_to(0);
        let after = window.show(&first)[&chat];
        assert_ne!(after.tree, before.tree);
        assert_eq!(after, Heard::nothing(chat, after.tree));
    }
}

#[test]
fn a_press_is_the_pressed_panes_alone() {
    let cards: [CardId; 4] = std::array::from_fn(|_| CardId::new());
    let [chat, beside, ..] = cards;
    let trees = |heard: HashMap<CardId, Heard>| [heard[&chat].tree, heard[&beside].tree];
    let mut first = Channel::new("first", &cards);
    let second = Channel::new("second", &[CardId::new()]);
    let mut window = Window::new();
    let before = trees(window.tell(&first, &[moved(), pressed(mouse::Button::Left)]));

    first.scroll_to(3);
    let away = window.tell(&first, &[released(mouse::Button::Left)]);
    assert!(!away.contains_key(&chat) && !away.contains_key(&beside));
    first.scroll_to(0);
    assert_eq!(trees(window.show(&first)), before, "as ever within a strip");

    window.show(&second);
    let after = trees(window.show(&first));
    assert_ne!(after[0], before[0], "it may have missed the release");
    assert_eq!(after[1], before[1]);
}

#[test]
fn a_pane_out_of_view_is_kept_until_a_strip_scrolls_to_it() {
    let cards: [CardId; 4] = std::array::from_fn(|_| CardId::new());
    let chat = cards[0];
    let mut first = Channel::new("first", &cards);
    let mut second = Channel::new("second", &[cards[1], cards[2], cards[3], chat]);
    let mut window = Window::new();
    let before = window.tell(&first, &used())[&chat];

    first.scroll_to(3);
    assert!(
        !window.show(&first).contains_key(&chat),
        "out of the strip's view"
    );
    assert!(
        !window.show(&second).contains_key(&chat),
        "and of the next one's"
    );
    second.scroll_to(3);
    assert_eq!(
        window.show(&second)[&chat],
        Heard::nothing(chat, before.tree)
    );
}
