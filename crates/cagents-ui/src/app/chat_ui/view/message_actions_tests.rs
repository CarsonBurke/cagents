//! Where a message's Copy and time are drawn over the transcript while the
//! pointer is on it: clear of every word, moving nothing.

use super::*;
use crate::app::chat_ui::test_support::{PlacedProse, PlacedTexts, laid_out, operated, said};
use iced::advanced::{Layout, Shell, clipboard, widget::Tree};
use iced::{Point, Rectangle, Size, Vector, mouse};

const WINDOW: Size = Size::new(1200.0, 900.0);

type Placed = Vec<(String, Rectangle)>;

/// A message `element` laid out `width` wide, this far down the window.
struct Drawn<'a> {
    element: Element<'a, Message>,
    tree: Tree,
    node: iced::advanced::layout::Node,
    renderer: cosmic::Renderer,
    size: Size,
    down: f32,
}

impl<'a> Drawn<'a> {
    fn new(mut element: Element<'a, Message>, width: f32, down: f32) -> Self {
        let renderer = crate::app::tests::headless_renderer();
        let size = Size::new(width, WINDOW.height);
        let (tree, node) = laid_out(&mut element, &renderer, size);
        Self {
            element,
            tree,
            node,
            renderer,
            size,
            down,
        }
    }

    fn bounds(&self) -> Rectangle {
        self.node.bounds() + Vector::new(0.0, self.down)
    }

    fn texts(&mut self) -> Placed {
        let down = Vector::new(0.0, self.down);
        let found = operated(
            &mut self.element,
            &mut self.tree,
            &self.node,
            &self.renderer,
            PlacedTexts::default(),
        );
        found
            .0
            .into_iter()
            .map(|(text, bounds)| (text, bounds + down))
            .collect()
    }

    fn prose(&mut self) -> Placed {
        let down = Vector::new(0.0, self.down);
        let found = operated(
            &mut self.element,
            &mut self.tree,
            &self.node,
            &self.renderer,
            PlacedProse::default(),
        );
        found
            .0
            .into_iter()
            .map(|(text, bounds)| (text, bounds + down))
            .collect()
    }

    /// Puts the pointer at `position`, and lays the message out again if that
    /// asked for it.
    fn point_at(&mut self, position: Point) {
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        self.element.as_widget_mut().update(
            &mut self.tree,
            &iced::Event::Mouse(mouse::Event::CursorMoved { position }),
            Layout::with_offset(Vector::new(0.0, self.down), &self.node),
            mouse::Cursor::Available(position),
            &self.renderer,
            &mut clipboard::Null,
            &mut shell,
            &Rectangle::with_size(WINDOW),
        );
        if shell.is_layout_invalid() {
            self.node = self.element.as_widget_mut().layout(
                &mut self.tree,
                &self.renderer,
                &iced::advanced::layout::Limits::new(Size::ZERO, self.size),
            );
        }
    }

    /// Where the actions float, once the pointer is on the message.
    fn floating(&mut self) -> Rectangle {
        let mut overlay = self
            .element
            .as_widget_mut()
            .overlay(
                &mut self.tree,
                Layout::with_offset(Vector::new(0.0, self.down), &self.node),
                &self.renderer,
                &Rectangle::with_size(WINDOW),
                Vector::ZERO,
            )
            .expect("the message is under the pointer");
        // The group of overlays spans the window; the actions are the
        // innermost of its first.
        let node = overlay.as_overlay_mut().layout(&self.renderer, WINDOW);
        let mut layout = Layout::new(&node);
        while layout.bounds().size() == WINDOW {
            layout = layout.children().next().expect("the actions");
        }
        layout.bounds()
    }
}

fn delivery(kind: chat::DeliveryKind, summary: &str, sender: &str, body: &str) -> chat::Item {
    chat::Item {
        id: "delivery".into(),
        role: chat::Role::User,
        content: ItemContent::Delivery {
            kind,
            from: String::new(),
            sender: sender.into(),
            summary: summary.into(),
            body: body.into(),
        },
        started_at: Some(1_000),
        at: Some(1_000),
    }
}

/// An agent that took a minute, and its report of nothing but that it is done.
fn report() -> (chat::Item, chat::Subagent) {
    let step = |at| {
        Arc::new(chat::Item {
            started_at: Some(at),
            at: Some(at),
            ..said("step", chat::Role::Assistant, "work")
        })
    };
    let agent = chat::Subagent {
        id: "agent".into(),
        status: chat::ToolStatus::Succeeded,
        items: vec![step(1_000), step(65_000)],
        ..super::tests::native_child_fixture()
    };
    let summary = "Agent \"Review what a restart does to a terminal\" finished";
    (
        delivery(chat::DeliveryKind::Report, summary, "agent", ""),
        agent,
    )
}

fn monitor() -> chat::Item {
    delivery(
        chat::DeliveryKind::Notice,
        "Monitor event: \"The build of the release branch on the slowest of the three machines \
         that make it\"",
        "",
        "It passed.",
    )
}

/// The words of a row fade before its actions, and everything after them, its
/// time first, stays where it is. The row keeps its height.
#[test]
fn a_rows_actions_take_their_room_from_its_words_alone() {
    let (report, agent) = report();
    for (item, timed) in [(report, true), (monitor(), false)] {
        let (mut runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
        Arc::make_mut(&mut runtime.snapshot).subagents = vec![agent.clone()];
        let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
        for width in [720.0, 360.0] {
            let element = runtime.delivery_view(
                &runtime.snapshot.items[0],
                &runtime.cache["delivery"],
                settings,
            );
            let mut row = Drawn::new(element, width, 0.0);
            let height = row.bounds().height;
            let before = row.texts();
            let (headline, words) = before
                .iter()
                .max_by_key(|(text, _)| text.len())
                .cloned()
                .unwrap();
            assert_eq!(
                before.iter().any(|(text, _)| text.contains("1m")),
                timed && width > 500.0,
                "a time gives way to a name it doesn't fit beside: {before:?}"
            );
            row.point_at(words.center());
            let after = row.texts();
            assert_eq!(row.bounds().height, height, "{headline} at {width}");

            let mut shortened = 0.0;
            for (text, was) in &before {
                let (_, is) = after
                    .iter()
                    .find(|(now, _)| now == text)
                    .unwrap_or_else(|| panic!("{text} went, leaving {after:?}"));
                assert_eq!(is.position(), was.position(), "{text} at {width}");
                if *text == headline {
                    shortened = was.width - is.width;
                } else {
                    assert_eq!(is, was, "{text} at {width}");
                }
            }
            // Copy and when it was said, on the first line, go in that room.
            assert!(shortened > 48.0, "{headline} at {width}: {shortened}");
            assert!(words.width - shortened > 48.0, "{headline} at {width}");
            // The date of a message sent in the first second of 1970.
            let said = after
                .iter()
                .filter(|(text, _)| text.contains("19"))
                .collect::<Vec<_>>();
            assert!(!said.is_empty(), "the message's time shows: {after:?}");
            for (text, at) in said {
                assert!(
                    at.x >= words.x + words.width - shortened
                        && at.x + at.width <= words.x + words.width,
                    "{text} at {at:?} beside {words:?}, {shortened} shorter"
                );
            }
        }
    }
}

/// Every message has its actions in the one place, beneath it at the end of
/// the column, whoever wrote it, however long it is and whatever the agent
/// does next, with Copy last there and the time first.
#[test]
fn every_message_has_its_actions_in_the_same_place() {
    let long = "Please make the settings page stop flickering when it loads, and keep the place \
                it was scrolled to. ";
    let text = |id: &str, role, text: &str, phase| chat::Item {
        at: Some(1_000),
        content: ItemContent::Text {
            text: text.into(),
            thinking: false,
            phase,
        },
        ..said(id, role, "")
    };
    let (reader, agent) = (chat::Role::User, chat::Role::Assistant);
    let items = [
        text("one word", reader, "ok", chat::Phase::Final),
        text("a paragraph", reader, &long.repeat(2), chat::Phase::Final),
        text("one to fold", reader, &long.repeat(40), chat::Phase::Final),
        text("a note", agent, "Looking.", chat::Phase::Commentary),
        text(
            "a long note",
            agent,
            &long.repeat(8),
            chat::Phase::Commentary,
        ),
        text("an answer", agent, "Done.", chat::Phase::Final),
    ];
    let (runtime, _handle) = frame_cost::live_runtime(&items);
    let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
    let column = super::super::layout::READING_COLUMN - 2.0 * step::GAP_M;
    for width in [column, 360.0] {
        for (index, item) in items.iter().enumerate() {
            let what = &item.id;
            let element = if item.role == reader {
                runtime.prompt_view(item)
            } else {
                let slot = turn::slot_of(item);
                runtime.text_view(index, item, &runtime.cache[what], slot, settings)
            };
            let mut drawn = Drawn::new(element, width, 20.0);
            let message = drawn.bounds();
            // Beside its words, where no one-word message reaches.
            drawn.point_at(Point::new(message.center_x(), message.center_y()));
            let actions = drawn.floating();
            assert_eq!(
                (actions.x + actions.width, actions.y),
                (width, message.y + message.height + MESSAGE_ACTION_GAP),
                "{what} at {width}"
            );
            assert!(
                actions.y + actions.height <= message.y + message.height + step::GAP_L,
                "{what}'s actions reach what follows it"
            );
            let pill: Vec<_> = drawn
                .texts()
                .into_iter()
                .filter(|(text, at)| at.y >= actions.y && text.contains("19"))
                .collect();
            let [(_, time)] = &pill[..] else {
                panic!("{what} has one time: {pill:?}");
            };
            assert!(
                (time.x - actions.x - MESSAGE_ACTION_PADDING[1]).abs() < 0.1,
                "{what} begins its actions with the time: {time:?} in {actions:?}"
            );
        }
    }
}

/// What was sent is as far from what follows as from what it follows,
/// whether it is words or several pictures or files.
#[test]
fn messages_are_evenly_apart() {
    let prompt = |id: &str| said(id, chat::Role::User, "Please look at this as well.");
    let items = [
        prompt("first"),
        prompt("second"),
        said("note", chat::Role::Assistant, "Looking."),
        said("answer", chat::Role::Assistant, "It is done."),
        prompt("third"),
    ];
    let (runtime, _handle) = frame_cost::live_runtime(&items);
    let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
    let mut rows = VirtualRows::new();
    for turn in runtime.turns.iter() {
        runtime.push_turn_rows(&mut rows, turn, 360.0, settings, true);
    }
    let gaps: Vec<f32> = rows
        .children
        .iter()
        .filter(|row| row.aliases.is_empty())
        .map(|row| row.estimate)
        .collect();
    assert_eq!(gaps, [step::GAP_L; 4]);
}

/// The actions of an open row are within its card, beneath what it opened.
#[test]
fn an_open_rows_actions_stay_in_its_card() {
    let item = delivery(
        chat::DeliveryKind::Report,
        "Agent \"Review restart safety\" finished",
        "",
        "A restart keeps every terminal.",
    );
    let (runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
    let target = runtime.target;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    drop(app.handle_chat_ui(Action::Toggle(target, item.id.clone().into())));
    let runtime = app.chat_runtime_mut(target).unwrap();
    // Its body is prepared once it is open.
    preparation::drain_fixture(runtime);
    let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
    for width in [720.0, 360.0] {
        let element = runtime.delivery_view(&item, &runtime.cache["delivery"], settings);
        let mut card = Drawn::new(element, width, 60.0);
        let prose = card.prose();
        let (_, words) = prose.last().expect("what was reported").clone();
        card.point_at(words.center());
        let actions = card.floating();
        let bounds = card.bounds();
        assert!(actions.y >= words.y + words.height, "{actions:?}");
        assert!(
            actions.y + actions.height <= bounds.y + bounds.height,
            "{actions:?} beneath {bounds:?} at {width}"
        );
    }
}
