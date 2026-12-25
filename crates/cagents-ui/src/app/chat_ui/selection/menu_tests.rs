//! The menu over a conversation's text, opened with the pointer and with keys.
use super::*;
use crate::app::chat_ui::test_support::{a11y_nodes, coded_key, said};
use crate::app::chat_ui::tests::{chat_runtime, live_app_for};
use iced::advanced::clipboard;
use iced::runtime::{UserInterface, user_interface::Cache};
use iced_accessibility::accesskit::Role;
use keyboard::key::{Code, Named};

type Ui<'a> = UserInterface<'a, Message, cosmic::Theme, cosmic::Renderer>;

const DOCS: &str = "https://example.com/docs";
const PULL_REQUEST: &str = "https://github.com/acme/widgets/pull/20";
const FILE: &str = "src/lib.rs:42";

const OF_TEXT: [&str; 2] = ["Copy", "Quote in your message"];
const OF_LINK: [&str; 2] = ["Open link", "Copy link"];
const OF_FILE: [&str; 2] = ["Open file", "Copy path"];

fn key(named: Named, code: Code) -> Event {
    Event::Keyboard(coded_key(named, code))
}

fn menu_key() -> Event {
    key(Named::ContextMenu, Code::ContextMenu)
}

fn shift_f10() -> Event {
    let mut event = coded_key(Named::F10, Code::F10);
    if let keyboard::Event::KeyPressed { modifiers, .. } = &mut event {
        *modifiers = keyboard::Modifiers::SHIFT;
    }
    Event::Keyboard(event)
}

/// What `events` publish with the pointer at `cursor`.
fn send(
    ui: &mut Ui<'_>,
    renderer: &mut cosmic::Renderer,
    events: &[Event],
    cursor: mouse::Cursor,
) -> Vec<Message> {
    let mut messages = Vec::new();
    let _ = ui.update(
        events,
        cursor,
        renderer,
        &mut clipboard::Null,
        &mut messages,
    );
    messages
}

/// Presses `event` and draws the frame that lays out what it opens.
fn press(ui: &mut Ui<'_>, renderer: &mut cosmic::Renderer, event: Event) -> Vec<Message> {
    let frame = Event::Window(iced::window::Event::RedrawRequested(
        iced::time::Instant::now(),
    ));
    let mut messages = send(ui, renderer, &[event], mouse::Cursor::Unavailable);
    messages.extend(send(ui, renderer, &[frame], mouse::Cursor::Unavailable));
    messages
}

/// Chooses the open menu's entry `index` with the arrow keys and Enter.
fn choose(ui: &mut Ui<'_>, renderer: &mut cosmic::Renderer, index: usize) -> Vec<Message> {
    let mut messages = Vec::new();
    for _ in 0..=index {
        messages.extend(press(ui, renderer, key(Named::ArrowDown, Code::ArrowDown)));
    }
    messages.extend(press(ui, renderer, key(Named::Enter, Code::Enter)));
    messages
}

/// The entries of the menu that is open, as a screen reader finds them.
fn entries(ui: &Ui<'_>) -> Vec<String> {
    let tree = ui.a11y_nodes(mouse::Cursor::Unavailable);
    a11y_nodes(&tree)
        .map(|node| node.node())
        .filter(|node| node.role() == Role::MenuItem)
        .filter_map(|node| node.label().map(str::to_owned))
        .filter(|label| !label.is_empty())
        .collect()
}

/// Where the link with the keyboard is, and its address.
fn keyed_link(ui: &mut Ui<'_>, renderer: &cosmic::Renderer) -> Option<(Point, String)> {
    let mut read = Read::new(None);
    ui.operate(renderer, &mut read);
    read.keyed_link
        .map(|(at, (_, link))| (at, link.to_string()))
}

/// Whether the card of [`PULL_REQUEST`] shows.
fn shows_card(ui: &mut Ui<'_>, renderer: &cosmic::Renderer) -> bool {
    struct Names(bool);
    impl Operation for Names {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn text(&mut self, _: Option<&widget::Id>, _: Rectangle, text: &str) {
            self.0 |= text.contains("acme/widgets #20");
        }
    }
    let mut names = Names(false);
    ui.operate(renderer, &mut names);
    names.0
}

/// Moves the keyboard on to the link to `address`, as Tab does.
fn tab_to(ui: &mut Ui<'_>, renderer: &cosmic::Renderer, address: &str) -> Point {
    for _ in 0..200 {
        let mut next: Box<dyn Operation> = Box::new(operation::focusable::focus_next::<()>());
        loop {
            ui.operate(renderer, next.as_mut());
            match next.finish() {
                operation::Outcome::Chain(then) => next = then,
                _ => break,
            }
        }
        if let Some((at, link)) = keyed_link(ui, renderer)
            && link == address
        {
            return at;
        }
    }
    panic!("Tab never reached {address}");
}

/// What the menu asked the app for, and of which link.
fn asked(messages: &[Message]) -> Vec<(&'static str, String)> {
    messages
        .iter()
        .filter_map(|message| match message {
            Message::ChatUi(
                asked @ (Action::OpenSharedDocument(_, link) | Action::CopyLink(_, link)),
            ) => Some((asked.name(), link.to_string())),
            Message::ChatUi(Action::OpenDocumentFrom(_, _, link)) => {
                Some(("OpenDocumentFrom", link.clone()))
            }
            Message::ChatUi(asked @ Action::TakeSelection(..)) => {
                Some((asked.name(), String::new()))
            }
            _ => None,
        })
        .collect()
}

/// Paragraphs in a transcript with its menu.
struct Conversation {
    renderer: cosmic::Renderer,
    cache: Cache,
    target: Target,
    paragraphs: Vec<markdown::Text>,
    bookmark: Rc<RefCell<Bookmark>>,
    link: MenuLink,
}

impl Conversation {
    fn new(paragraphs: &[String]) -> Self {
        Self {
            renderer: crate::app::tests::headless_renderer(),
            cache: Cache::new(),
            target: Target {
                card: CardId::new(),
                generation: 0,
            },
            paragraphs: paragraphs
                .iter()
                .map(|text| {
                    let content = markdown::Content::parse_labelled(
                        text,
                        Arc::new(pull_request_links::fixture::fixture()),
                    );
                    let markdown::Item::Paragraph(text) = &content.items()[0] else {
                        panic!("paragraph fixture");
                    };
                    text.clone()
                })
                .collect(),
            bookmark: Rc::default(),
            link: MenuLink::default(),
        }
    }

    fn of_links() -> Self {
        Self::new(&[
            format!("See {PULL_REQUEST} and [the docs]({DOCS}) or [the file]({FILE})."),
            "Nothing to follow here.".to_owned(),
        ])
    }

    fn with<R>(&mut self, act: impl FnOnce(&mut Ui<'static>, &mut cosmic::Renderer) -> R) -> R {
        let style =
            design::markdown_settings(&cosmic::Theme::light(), design::TEXT_TRANSCRIPT).style;
        let paragraphs = self.paragraphs.iter().zip(1..).map(|(text, identity)| {
            selectable_prose::labelled_text(
                text.spans(style),
                text.inlines(),
                design::TEXT_TRANSCRIPT.into(),
                iced::Font::DEFAULT,
                self.target,
                None,
                Some(selectable_prose::Logical::new(identity, 0)),
            )
        });
        let transcript = transcript_virtualized(
            widget::scrollable(widget::column::with_children(
                paragraphs.collect::<Vec<_>>(),
            ))
            .width(Length::Fill)
            .height(Length::Fill),
            self.target,
            None,
            None,
            None,
            self.bookmark.clone(),
            self.link.clone(),
        );
        let mut ui = UserInterface::build(
            with_menu(
                transcript,
                self.target,
                self.bookmark.clone(),
                self.link.clone(),
            ),
            Size::new(600.0, 400.0),
            std::mem::take(&mut self.cache),
            &mut self.renderer,
        );
        let result = act(&mut ui, &mut self.renderer);
        self.cache = ui.into_cache();
        result
    }

    /// Where the start of the paragraph with `words` is, if it is in view.
    fn start_of(&mut self, words: &str) -> Option<Point> {
        self.with(|ui, renderer| {
            let mut read = Read::new(None);
            ui.operate(renderer, &mut read);
            read.blocks
                .iter()
                .find(|block| block.plain.contains(words))
                .and_then(|block| block.visible)
                .map(|visible| Point::new(visible.x + 2.0, visible.center_y()))
        })
    }

    fn right_click(&mut self, at: Point) {
        self.with(|ui, renderer| {
            for click in [
                mouse::Event::ButtonPressed(mouse::Button::Right),
                mouse::Event::ButtonReleased(mouse::Button::Right),
            ] {
                send(
                    ui,
                    renderer,
                    &[Event::Mouse(click)],
                    mouse::Cursor::Available(at),
                );
            }
        });
        self.frame();
    }

    fn frame(&mut self) {
        let now = Event::Window(iced::window::Event::RedrawRequested(
            iced::time::Instant::now(),
        ));
        self.with(|ui, renderer| send(ui, renderer, &[now], mouse::Cursor::Unavailable));
    }

    fn entries(&mut self) -> Vec<String> {
        self.with(|ui, _| entries(ui))
    }
}

/// The menu of a link the pointer is on starts with what is for that link,
/// and the menu of other text has nothing for one.
#[test]
fn a_right_click_on_a_link_offers_that_link() {
    for (address, offered) in [(DOCS, OF_LINK), (PULL_REQUEST, OF_LINK), (FILE, OF_FILE)] {
        for (index, does) in ["OpenSharedDocument", "CopyLink"].into_iter().enumerate() {
            let mut chat = Conversation::of_links();
            let at = chat.with(|ui, renderer| tab_to(ui, renderer, address));
            chat.right_click(at);
            assert_eq!(chat.entries(), offered, "{address}");
            assert!(
                chat.bookmark.borrow().range().is_none(),
                "it selects nothing"
            );
            let messages = chat.with(|ui, renderer| choose(ui, renderer, index));
            assert_eq!(asked(&messages), [(does, address.to_owned())]);
            assert!(chat.entries().is_empty(), "the menu closed");

            let plain = chat.start_of("Nothing to follow").unwrap();
            chat.right_click(plain);
            assert_eq!(chat.entries(), OF_TEXT, "no link is there");
        }
    }
}

/// Copying an address costs nobody what they had selected. Selected with the
/// text around it, a link has a menu for both.
#[test]
fn a_right_click_on_a_link_keeps_what_is_selected() {
    let mut chat = Conversation::of_links();
    let at = chat.with(|ui, renderer| tab_to(ui, renderer, DOCS));
    let selection = |chat: &Conversation| {
        let bookmark = chat.bookmark.borrow();
        bookmark.anchor.zip(bookmark.end)
    };
    for (words, offered) in [
        ("Nothing to follow", OF_LINK.to_vec()),
        ("See ", [OF_LINK, OF_TEXT].concat()),
    ] {
        // The menu of plain text selects its paragraph.
        let start = chat.start_of(words).unwrap();
        chat.right_click(start);
        assert_eq!(chat.entries(), OF_TEXT, "{words}");
        chat.with(|ui, renderer| press(ui, renderer, key(Named::Escape, Code::Escape)));
        assert!(chat.entries().is_empty(), "{words}");
        assert!(chat.bookmark.borrow().range().is_some(), "{words}");
        let selected = selection(&chat);

        chat.right_click(at);
        assert_eq!(chat.entries(), offered, "{words}");
        assert_eq!(selection(&chat), selected, "{words}");
        chat.with(|ui, renderer| press(ui, renderer, key(Named::Escape, Code::Escape)));
    }
}

/// The Menu key and Shift+F10 open the menu of the link that has the keyboard,
/// which Escape leaves with it.
#[test]
fn a_menu_key_offers_the_focused_link_and_escape_returns_to_it() {
    for address in [PULL_REQUEST, DOCS, FILE] {
        let offered = if address == FILE { OF_FILE } else { OF_LINK };
        for opens in [menu_key(), shift_f10()] {
            let mut chat = Conversation::of_links();
            let at = chat.with(|ui, renderer| tab_to(ui, renderer, address));
            let focused = Some((at, address.to_owned()));
            for index in 0..2 {
                chat.with(|ui, renderer| press(ui, renderer, opens.clone()));
                assert_eq!(chat.entries(), offered, "nothing is selected to copy");

                let messages =
                    chat.with(|ui, renderer| press(ui, renderer, key(Named::Escape, Code::Escape)));
                assert!(asked(&messages).is_empty());
                assert!(chat.entries().is_empty());
                assert_eq!(
                    chat.with(|ui, renderer| keyed_link(ui, renderer)),
                    focused,
                    "the link has the keyboard again"
                );

                chat.with(|ui, renderer| press(ui, renderer, opens.clone()));
                let messages = chat.with(|ui, renderer| choose(ui, renderer, index));
                let does = ["OpenSharedDocument", "CopyLink"][index];
                assert_eq!(asked(&messages), [(does, address.to_owned())]);
            }
        }
    }
}

/// The card of a pull request the pointer rests on makes way for a menu a key
/// opens, whether it shows by then or not: the menu has the first Escape.
#[test]
fn a_menu_key_closes_the_card_the_pointer_opened() {
    for (on_link, card_shows) in [(true, true), (true, false), (false, true)] {
        let mut chat = Conversation::of_links();
        let rests = chat.with(|ui, renderer| tab_to(ui, renderer, PULL_REQUEST));
        let start = chat.start_of("Nothing to follow").unwrap();
        let send_at = |chat: &mut Conversation, event: Event, at: Point| {
            chat.with(|ui, renderer| send(ui, renderer, &[event], mouse::Cursor::Available(at)));
        };
        let frame_at = |chat: &mut Conversation, at: Point| {
            let now = iced::time::Instant::now();
            let frame = Event::Window(iced::window::Event::RedrawRequested(now));
            send_at(chat, frame, at);
        };
        if on_link {
            chat.with(|ui, renderer| tab_to(ui, renderer, DOCS));
        } else {
            let end = Point::new(start.x + 60.0, start.y);
            for (event, at) in [
                (mouse::Event::ButtonPressed(mouse::Button::Left), start),
                (mouse::Event::CursorMoved { position: end }, end),
                (mouse::Event::ButtonReleased(mouse::Button::Left), end),
            ] {
                send_at(&mut chat, Event::Mouse(event), at);
            }
        }
        let keyed = chat.with(|ui, renderer| keyed_link(ui, renderer));
        assert_eq!(keyed.is_some(), on_link);

        let moved = mouse::Event::CursorMoved { position: rests };
        send_at(&mut chat, Event::Mouse(moved), rests);
        if card_shows {
            std::thread::sleep(crate::interaction::HOVER_CARD_DELAY);
            frame_at(&mut chat, rests);
            assert!(chat.with(|ui, renderer| shows_card(ui, renderer)));
        }

        send_at(&mut chat, menu_key(), rests);
        if !card_shows {
            std::thread::sleep(crate::interaction::HOVER_CARD_DELAY);
        }
        frame_at(&mut chat, rests);
        assert!(!chat.with(|ui, renderer| shows_card(ui, renderer)));
        let offered = if on_link { OF_LINK } else { OF_TEXT };
        assert_eq!(chat.entries(), offered);

        send_at(&mut chat, key(Named::Escape, Code::Escape), rests);
        frame_at(&mut chat, rests);
        assert!(chat.entries().is_empty(), "one Escape closes the menu");
        assert_eq!(
            chat.with(|ui, renderer| keyed_link(ui, renderer)),
            keyed,
            "the keyboard is where it was"
        );
    }
}

/// Text stays selected as it is scrolled out of view, and so does its menu
/// stay a key away.
#[test]
fn a_menu_key_reaches_a_selection_that_is_scrolled_out_of_view() {
    let lines: Vec<_> = (0..80).map(|line| format!("line {line} of many")).collect();
    let mut chat = Conversation::new(&lines);
    let start = chat.start_of("line 0 of").unwrap();
    let end = Point::new(start.x + 60.0, start.y);
    chat.with(|ui, renderer| {
        for (event, at) in [
            (mouse::Event::ButtonPressed(mouse::Button::Left), start),
            (mouse::Event::CursorMoved { position: end }, end),
            (mouse::Event::ButtonReleased(mouse::Button::Left), end),
        ] {
            send(
                ui,
                renderer,
                &[Event::Mouse(event)],
                mouse::Cursor::Available(at),
            );
        }
        let now = iced::time::Instant::now();
        let wheel = mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Lines { x: 0.0, y: -20.0 },
        };
        let frame = |after| {
            Event::Window(iced::window::Event::RedrawRequested(
                now + std::time::Duration::from_millis(after),
            ))
        };
        for event in [Event::Mouse(wheel), frame(0), frame(200), frame(1_000)] {
            send(ui, renderer, &[event], mouse::Cursor::Available(end));
        }
    });
    assert!(chat.bookmark.borrow().range().is_some());
    assert_eq!(chat.start_of("line 0 of"), None, "it scrolled away");

    chat.with(|ui, renderer| press(ui, renderer, menu_key()));
    assert_eq!(chat.entries(), OF_TEXT);
    let messages = chat.with(|ui, renderer| choose(ui, renderer, 0));
    assert_eq!(asked(&messages), [("TakeSelection", String::new())]);
}

/// In the chat itself, the menu opens a link as a click there does: from the
/// chat's own folder.
#[test]
fn the_chats_menu_opens_a_link_as_a_click_does() {
    let (mut app, card, _) = live_app_for(Provider::Claude, Some("link-menu"));
    let mut snapshot = (*chat_runtime(&app, card).snapshot).clone();
    snapshot.generation += 1;
    snapshot.items = vec![Arc::new(said(
        "answer",
        chat::Role::Assistant,
        format!("See [the file]({FILE})."),
    ))];
    show_chat_snapshot_for_test(&mut app, card, snapshot);
    let mut renderer = crate::app::tests::headless_renderer();
    let mut ui = UserInterface::build(
        app.card_view(card, true, false),
        Size::new(720.0, 800.0),
        Cache::new(),
        &mut renderer,
    );
    tab_to(&mut ui, &renderer, FILE);
    press(&mut ui, &mut renderer, menu_key());
    assert_eq!(entries(&ui), OF_FILE);
    let messages = choose(&mut ui, &mut renderer, 0);
    assert_eq!(asked(&messages), [("OpenDocumentFrom", FILE.to_owned())]);
}

/// A link is copied as written, and a file as the path it has on the computer
/// the chat works on.
#[tokio::test]
async fn copying_a_link_writes_its_address_or_its_files_path() {
    use iced::futures::StreamExt;
    let _context = text_copy::isolated_context();
    let (mut app, card, target) = live_app_for(Provider::Claude, Some("copied-link"));
    let folder = chat_runtime(&app, card)
        .session
        .launch
        .recipe
        .working_directory
        .clone();
    let path = folder.join("src/lib.rs").to_string_lossy().into_owned();
    for (link, text, said) in [
        (DOCS, DOCS, "Copied link"),
        (PULL_REQUEST, PULL_REQUEST, "Copied link"),
        (FILE, path.as_str(), "Copied path"),
    ] {
        let task = app.handle_chat_ui(Action::CopyLink(target, link.into()));
        let effects = iced::runtime::task::into_stream(task)
            .expect("a clipboard write")
            .collect::<Vec<_>>()
            .await;
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                iced::runtime::Action::Clipboard(
                    iced::runtime::clipboard::Action::Write { contents, .. }
                ) if contents == text
            )),
            "{link}"
        );
        let notice = app.status.as_ref().map(|notice| notice.message.as_str());
        assert_eq!(notice, Some(said), "{link}");
    }
}
