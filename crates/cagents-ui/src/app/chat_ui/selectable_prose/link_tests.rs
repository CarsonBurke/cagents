//! Links as stops of the keyboard's and of a screen reader's (#6635).

use super::super::test_support::{a11y_nodes, coded_key, said};
use super::super::tests::{chat_runtime, live_app_for};
use super::*;
use iced::advanced::clipboard;
use iced::advanced::renderer::Headless;
use iced::advanced::widget::Operation;
use iced::runtime::{UserInterface, user_interface::Cache};
use iced_accessibility::accesskit::{self, Role};
use keyboard::key::{Code, Named};

type Ui = UserInterface<'static, Message, cosmic::Theme, cosmic::Renderer>;

const PULL_REQUEST: &str = "https://github.com/acme/widgets/pull/20";
const DOCS: &str = "https://example.com/docs";

/// The controls Tab stops on: ID, bounds and whether each has the keyboard.
#[derive(Default)]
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
        if let Some(id) = id {
            self.0.push((id.clone(), bounds, state.is_focused()));
        }
    }
}

/// Visits the state of every text.
struct Texts<F>(F);

impl<F: FnMut(&mut State) + Send> Operation for Texts<F> {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
    fn custom(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn std::any::Any) {
        if let Some(state) = state.downcast_mut::<State>() {
            (self.0)(state);
        }
    }
}

fn walk<'a>(
    ui: &mut UserInterface<'a, Message, cosmic::Theme, cosmic::Renderer>,
    renderer: &cosmic::Renderer,
    mut operation: Box<dyn Operation>,
) {
    loop {
        ui.operate(renderer, operation.as_mut());
        match operation.finish() {
            operation::Outcome::Chain(next) => operation = next,
            _ => break,
        }
    }
}

fn paragraph(markdown: &str) -> markdown::Text {
    let content = markdown::Content::parse_labelled(
        markdown,
        Arc::new(pull_request_links::fixture::fixture()),
    );
    let markdown::Item::Paragraph(text) = &content.items()[0] else {
        panic!("paragraph fixture");
    };
    text.clone()
}

fn style() -> markdown::Style {
    design::markdown_settings(&cosmic::Theme::light(), design::TEXT_TRANSCRIPT).style
}

fn key(named: Named, code: Code) -> Event {
    Event::Keyboard(coded_key(named, code))
}

fn enter() -> Event {
    key(Named::Enter, Code::Enter)
}

fn space() -> Event {
    let key = keyboard::Key::Character(" ".into());
    Event::Keyboard(keyboard::Event::KeyPressed {
        modified_key: key.clone(),
        key,
        physical_key: keyboard::key::Physical::Code(Code::Space),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
        text: Some(" ".into()),
        repeat: false,
    })
}

fn held(mut event: Event) -> Event {
    if let Event::Keyboard(keyboard::Event::KeyPressed { repeat, .. }) = &mut event {
        *repeat = true;
    }
    event
}

fn with_control(mut event: Event) -> Event {
    if let Event::Keyboard(keyboard::Event::KeyPressed { modifiers, .. }) = &mut event {
        *modifiers = keyboard::Modifiers::CTRL;
    }
    event
}

/// Paragraphs above one another, as an answer has them.
struct Page {
    renderer: cosmic::Renderer,
    cache: Cache,
    target: Target,
    width: f32,
    /// The logical text the first paragraph is.
    first: u64,
    paragraphs: Vec<markdown::Text>,
}

impl Page {
    fn new(paragraphs: &[&str]) -> Self {
        Self {
            renderer: crate::app::tests::headless_renderer(),
            cache: Cache::new(),
            target: Target {
                card: CardId::new(),
                generation: 0,
            },
            width: 600.0,
            first: 1,
            paragraphs: paragraphs.iter().copied().map(paragraph).collect(),
        }
    }

    fn with<R>(&mut self, act: impl FnOnce(&mut Ui, &mut cosmic::Renderer) -> R) -> R {
        let paragraphs = self
            .paragraphs
            .iter()
            .zip(self.first..)
            .map(|(text, identity)| {
                labelled_text(
                    text.spans(style()),
                    text.inlines(),
                    design::TEXT_TRANSCRIPT.into(),
                    iced::Font::DEFAULT,
                    self.target,
                    None,
                    Some(Logical::new(identity, 0)),
                )
            })
            .collect::<Vec<_>>();
        let mut ui = UserInterface::build(
            widget::column::with_children(paragraphs),
            Size::new(self.width, 600.0),
            std::mem::take(&mut self.cache),
            &mut self.renderer,
        );
        let result = act(&mut ui, &mut self.renderer);
        self.cache = ui.into_cache();
        result
    }

    /// What `event` publishes, and whether something took it.
    fn sends(&mut self, event: Event) -> (Vec<Message>, bool) {
        self.with(|ui, renderer| {
            let mut messages = Vec::new();
            let (_, statuses) = ui.update(
                &[event],
                mouse::Cursor::Unavailable,
                renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            (messages, statuses == [iced::event::Status::Captured])
        })
    }

    fn draws_a_frame(&mut self) {
        let now = iced::time::Instant::now();
        let (messages, _) = self.sends(Event::Window(iced::window::Event::RedrawRequested(now)));
        assert!(messages.is_empty());
    }

    fn tab(&mut self) {
        self.with(|ui, renderer| {
            walk(
                ui,
                renderer,
                Box::new(operation::focusable::focus_next::<()>()),
            );
        });
    }

    fn shift_tab(&mut self) {
        self.with(|ui, renderer| {
            walk(
                ui,
                renderer,
                Box::new(operation::focusable::focus_previous::<()>()),
            );
        });
    }

    fn stops(&mut self) -> Vec<(Id, Rectangle, bool)> {
        self.with(|ui, renderer| {
            let mut stops = Stops::default();
            ui.operate(renderer, &mut stops);
            stops.0
        })
    }

    fn focused(&mut self) -> Option<usize> {
        self.stops().iter().position(|(.., focused)| *focused)
    }

    fn links(&mut self) -> Vec<markdown::Uri> {
        self.with(|ui, renderer| {
            let mut links = Vec::new();
            ui.operate(
                renderer,
                &mut Texts(|state: &mut State| {
                    links.extend(state.stops.iter().map(|stop| stop.uri.clone()));
                }),
            );
            links
        })
    }

    fn opens(&self, messages: &[Message], uri: &str) -> bool {
        matches!(
            messages,
            [Message::ChatUi(Action::OpenSharedDocument(target, opened))]
                if *target == self.target && &**opened == uri
        )
    }

    fn pixels(&mut self) -> Vec<u8> {
        let size = Size::new(600, 200);
        self.with(|ui, renderer| {
            ui.draw(
                renderer,
                &cosmic::Theme::light(),
                &renderer::Style {
                    text_color: iced::Color::BLACK,
                    ..renderer::Style::default()
                },
                mouse::Cursor::Unavailable,
            );
            renderer.screenshot(size, 1.0, iced::Color::WHITE)
        })
    }
}

fn two_paragraphs() -> Page {
    Page::new(&[
        &format!("See {PULL_REQUEST} and [the docs]({DOCS})."),
        "Nothing to follow here.",
        "Then [the end](https://example.com/end).",
    ])
}

#[test]
fn tab_visits_each_link_once_in_reading_order() {
    let mut page = two_paragraphs();
    let links = page.links();
    assert_eq!(
        links.iter().map(|uri| &**uri).collect::<Vec<_>>(),
        [PULL_REQUEST, DOCS, "https://example.com/end"],
        "a pull request's glyph and label are one link"
    );
    assert_eq!(page.stops().len(), 3, "text without links has no stop");
    for expected in 0..3 {
        page.tab();
        assert_eq!(page.focused(), Some(expected));
    }
    for expected in [1, 0] {
        page.shift_tab();
        assert_eq!(page.focused(), Some(expected));
    }
}

#[test]
fn enter_opens_the_focused_link_once() {
    let mut page = two_paragraphs();
    // As in the transcript, where the text's selection is another's to keep.
    page.with(|ui, renderer| {
        ui.operate(
            renderer,
            &mut Texts(|state: &mut State| state.managed = true),
        );
    });
    let (messages, captured) = page.sends(enter());
    assert!(messages.is_empty() && !captured, "no link has the keyboard");
    page.tab();
    page.tab();
    let (messages, captured) = page.sends(enter());
    assert!(page.opens(&messages, DOCS) && captured);
    let (messages, captured) = page.sends(held(enter()));
    assert!(messages.is_empty() && captured, "held down, it opens once");
    let (messages, captured) = page.sends(with_control(enter()));
    assert!(
        messages.is_empty() && !captured,
        "a chord is not the link's"
    );
}

#[test]
fn space_opens_a_plain_link_and_the_menu_key_leaves_it() {
    let mut page = two_paragraphs();
    page.tab();
    page.tab();
    let (messages, captured) = page.sends(space());
    assert!(page.opens(&messages, DOCS) && captured);
    let (messages, captured) = page.sends(key(Named::ContextMenu, Code::ContextMenu));
    assert!(messages.is_empty() && !captured);
    assert_eq!(page.focused(), Some(1));
}

#[test]
fn space_moves_to_a_pull_requests_card_and_escape_returns() {
    let mut page = two_paragraphs();
    let links = page.links().len();
    page.tab();
    for opens in [space(), key(Named::ContextMenu, Code::ContextMenu)] {
        let (messages, captured) = page.sends(opens);
        assert!(messages.is_empty() && captured);
        page.draws_a_frame();
        assert!(page.stops().len() > links, "the card's controls are stops");
        assert_eq!(page.focused(), Some(links), "its first has the keyboard");

        let (messages, captured) = page.sends(held(space()));
        assert!(messages.is_empty() && captured, "the same press, held down");
        let (messages, _) = page.sends(space());
        assert!(matches!(
            messages.as_slice(),
            [Message::PullRequestUi(
                pull_request_ui::Action::OpenInBrowser(_)
            )]
        ));

        let (_, captured) = page.sends(key(Named::Escape, Code::Escape));
        assert!(captured);
        page.draws_a_frame();
        assert_eq!(page.stops().len(), links);
        assert_eq!(page.focused(), Some(0), "back on the link");
    }

    // The next key is the link's even before a frame is drawn.
    page.sends(space());
    page.sends(key(Named::Escape, Code::Escape));
    let (messages, _) = page.sends(enter());
    assert!(page.opens(&messages, PULL_REQUEST));
}

#[test]
fn a_press_elsewhere_takes_the_keyboard_off_a_link() {
    let mut page = two_paragraphs();
    page.tab();
    page.sends(Event::Mouse(mouse::Event::ButtonPressed(
        mouse::Button::Left,
    )));
    assert_eq!(page.focused(), None);
}

#[test]
fn a_streamed_answer_keeps_the_keyboard_on_its_link() {
    let mut page = Page::new(&["**See [a](https://example.com/a) and [b](https://example.com/b)"]);
    page.tab();
    page.tab();
    let id = page.stops()[1].0.clone();
    for grown in [
        "**See [a](https://example.com/a) and [b](https://example.com/b), then",
        "**See [a](https://example.com/a) and [b](https://example.com/b), then** more",
    ] {
        page.paragraphs = vec![paragraph(grown)];
        let stops = page.stops();
        assert_eq!(stops.len(), 2, "{grown}");
        assert!(stops[1].0 == id && stops[1].2, "{grown}");
    }
    page.paragraphs = vec![paragraph("See [a](https://example.com/a) alone")];
    assert_eq!(page.focused(), Some(0), "the nearest link before it");
    page.first = 7;
    assert_eq!(page.focused(), None, "another text's links are not these");
}

#[test]
fn a_link_that_wraps_is_one_stop_with_a_ring_on_each_line() {
    let label = "a label that is long enough to take several lines here";
    let mut page = Page::new(&[&format!("See [{label}]({DOCS}) now.")]);
    page.width = 160.0;
    let stops = page.stops();
    assert_eq!(stops.len(), 1);
    let mut lines = Vec::new();
    page.with(|ui, renderer| {
        ui.operate(
            renderer,
            &mut Texts(|state: &mut State| lines = state.stop_lines()[0].clone()),
        );
    });
    assert!(lines.len() > 1);
    assert!(lines.windows(2).all(|pair| pair[0].y < pair[1].y));
    assert_eq!(enclosing(&lines), Some(stops[0].1));

    page.width = 600.0;
    let plain = page.pixels();
    page.tab();
    assert_ne!(plain, page.pixels(), "the focused link shows it");
}

#[test]
fn long_text_keeps_its_links_while_it_is_laid_out_again() {
    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let cache = flow_layout::Cache::default();
    let limits = layout::Limits::new(Size::ZERO, Size::new(200.0, f32::INFINITY));
    let words = "word ".repeat(500);
    let link = format!("[a label that is long enough to take several lines]({DOCS})");
    let show = |markdown: &str| {
        flow_source(
            iced::Pixels(16.0),
            iced::Font::DEFAULT,
            target,
            None,
            Logical::new(42, 0),
            cache.markdown_entry(42, paragraph(markdown), style()),
        )
    };
    let mut element = show(&format!("{words}{link} **tail"));
    let mut tree = Tree::new(&element);
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert!(cache.complete_fixture());
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let state = tree.state.downcast_mut::<State>();
    assert_eq!(state.stops.len(), 1);
    let lines = state.stop_lines()[0].clone();
    assert!(lines.len() > 1);
    assert!(lines.windows(2).all(|pair| pair[0].y < pair[1].y));
    let id = state.stops[0].id.clone();
    state.focused_link = Some(0);

    element = show(&format!("{words}{link} **tail** end"));
    tree.diff(element.as_widget_mut());
    for ready in [false, true] {
        if ready {
            assert!(cache.complete_fixture());
        }
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let state = tree.state.downcast_ref::<State>();
        assert_eq!(state.flow_ready.is_some(), ready);
        assert_eq!(state.focused_link, Some(0));
        assert!(state.stops[0].id == id);
        assert_eq!(state.stop_lines()[0], lines);
    }
}

#[test]
fn a_screen_reader_finds_and_presses_each_link() {
    let mut page = two_paragraphs();
    let links = |page: &mut Page| {
        page.with(|ui, _| {
            let tree = ui.a11y_nodes(mouse::Cursor::Unavailable);
            a11y_nodes(&tree)
                .map(|node| node.node())
                .filter(|node| node.role() == Role::Link)
                .map(|node| {
                    (
                        node.label().map(str::to_owned),
                        node.url().map(str::to_owned),
                        node.bounds(),
                        node.is_expanded(),
                    )
                })
                .collect::<Vec<_>>()
        })
    };
    let stops = page.stops();
    let found = links(&mut page);
    assert_eq!(found.len(), 3);
    assert_eq!(found[1].0.as_deref(), Some("the docs"));
    assert_eq!(found[1].1.as_deref(), Some(DOCS));
    assert_eq!(found[1].3, None);
    assert_eq!(found[0].3, Some(false), "a pull request's card is closed");
    for ((_, _, bounds, _), (_, stop, _)) in found.iter().zip(&stops) {
        let bounds = bounds.expect("bounds");
        assert_eq!((bounds.x0 as f32, bounds.y0 as f32), (stop.x, stop.y));
    }

    let (messages, _) = page.sends(Event::A11y(
        stops[1].0.clone(),
        accesskit::ActionRequest {
            action: accesskit::Action::Click,
            target_tree: accesskit::TreeId::ROOT,
            target_node: accesskit::NodeId(0),
            data: None,
        },
    ));
    assert!(page.opens(&messages, DOCS));

    // The card is an overlay, whose nodes the window leaves out.
    page.tab();
    page.sends(space());
    page.draws_a_frame();
    assert_eq!(links(&mut page)[0].3, Some(true));
    let buttons = page.with(|ui, _| {
        let tree = ui.a11y_nodes(mouse::Cursor::Unavailable);
        a11y_nodes(&tree)
            .filter(|node| node.node().role() == Role::Button)
            .count()
    });
    assert!(buttons > 0, "the card's controls");
}

/// In the chat itself, with a message written: Enter on a link opens it and
/// sends nothing.
#[test]
fn enter_on_a_link_sends_no_draft() {
    let (mut app, card, target) = live_app_for(Provider::Claude, Some("link-keys"));
    let mut snapshot = (*chat_runtime(&app, card).snapshot).clone();
    snapshot.generation += 1;
    snapshot.items = vec![said(
        "answer",
        chat::Role::Assistant,
        format!("See [the docs]({DOCS})."),
    )];
    show_chat_snapshot_for_test(&mut app, card, snapshot);
    app.chat_runtime_mut(target)
        .unwrap()
        .replace_draft(text_editor::Content::with_text("A draft"));

    let mut renderer = crate::app::tests::headless_renderer();
    let mut ui = UserInterface::build(
        app.card_view(card, true, false),
        Size::new(720.0, 800.0),
        Cache::new(),
        &mut renderer,
    );
    let mut link = None;
    ui.operate(
        &renderer,
        &mut Texts(|state: &mut State| {
            if let Some(stop) = state.stops.first() {
                link = Some(stop.id.clone());
            }
        }),
    );
    let link = link.expect("the answer's link");
    walk(
        &mut ui,
        &renderer,
        Box::new(operation::focusable::focus::<()>(link)),
    );
    let mut messages = Vec::new();
    ui.update(
        &[enter()],
        mouse::Cursor::Unavailable,
        &mut renderer,
        &mut clipboard::Null,
        &mut messages,
    );
    let asked = messages
        .iter()
        .filter_map(|message| match message {
            // These only say where the keyboard is.
            Message::ChatUi(
                Action::RequestKeyboard(..)
                | Action::ComposerCursor(..)
                | Action::Composer(_, text_editor::Action::ClearSelection),
            ) => None,
            Message::ChatUi(action) => Some(action.name()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(asked, ["OpenSharedDocument"]);
}
