//! Keyboard reach of the chat's own controls (#3444).

use super::*;
use crate::app::dialog_ui::tests::{key_control, key_press};

/// Keyboard focus reaches a composer notice's Dismiss: Shift+Tab from the
/// message field passes the `+` and lands on it, Enter dismisses the notice,
/// and Tab goes back the same way. The notice's icon button is a Tab stop
/// like the model picker (#3444).
#[test]
fn shift_tab_from_the_composer_reaches_a_notice_dismiss() {
    shift_tab_reaches_dismiss(
        |runtime| {
            runtime.restored_waiting = Some(RestoredWaiting {
                count: 1,
                whole: true,
                delivery: RecoveredDelivery::Uncertain,
            });
        },
        |message, target| matches!(message, Message::ChatUi(Action::DismissRestoredWaiting(found)) if *found == target),
    );
    // The note a refused attempt leaves, such as attachments the provider
    // can't take, which #3444 found unreachable.
    shift_tab_reaches_dismiss(
        |runtime| {
            runtime.note_attempt("This provider can't take attachments.");
            runtime.settle_composer_note();
        },
        |message, target| matches!(message, Message::ChatUi(Action::DismissComposerNote(found)) if *found == target),
    );
}

/// Shift+Tab from the message field of a draft chat that `notice` puts a
/// notice above reaches the `+`, then the control whose Enter publishes
/// what `dismisses` accepts, and Tab returns to the `+`.
fn shift_tab_reaches_dismiss(
    notice: impl FnOnce(&mut super::super::Runtime),
    dismisses: impl Fn(&Message, Target) -> bool,
) {
    use iced::advanced::{
        clipboard,
        widget::{Operation, operation},
    };
    use iced::runtime::{UserInterface, user_interface::Cache};
    type Ui<'a> = UserInterface<'a, Message, cosmic::Theme, cosmic::Renderer>;

    fn run(ui: &mut Ui<'_>, renderer: &cosmic::Renderer, mut operation: Box<dyn Operation>) {
        loop {
            ui.operate(renderer, operation.as_mut());
            match operation.finish() {
                operation::Outcome::Chain(next) => operation = next,
                _ => break,
            }
        }
    }
    /// What Enter on the focused control publishes.
    fn press(ui: &mut Ui<'_>, renderer: &mut cosmic::Renderer) -> Vec<Message> {
        let enter = iced::keyboard::Key::Named(iced::keyboard::key::Named::Enter);
        let mut messages = Vec::new();
        ui.update(
            &[iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
                key: enter.clone(),
                modified_key: enter,
                physical_key: iced::keyboard::key::Physical::Code(iced::keyboard::key::Code::Enter),
                location: iced::keyboard::Location::Standard,
                modifiers: iced::keyboard::Modifiers::empty(),
                text: None,
                repeat: false,
            })],
            iced::mouse::Cursor::Unavailable,
            renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        messages
    }
    let presses_plus = |messages: &[Message]| {
        messages
            .iter()
            .any(|message| matches!(message, Message::ChatUi(Action::ComposerActions(..))))
    };

    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = super::super::tests::draft_chat_for_provider(&mut app, Provider::Codex);
    let target = {
        let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) else {
            panic!("draft chat");
        };
        notice(runtime);
        runtime.target
    };
    let mut renderer = crate::app::tests::headless_renderer();
    let mut ui = UserInterface::build(
        app.card_view(card, true, false),
        iced::Size::new(720.0, 800.0),
        Cache::new(),
        &mut renderer,
    );
    run(
        &mut ui,
        &renderer,
        Box::new(operation::focusable::focus::<()>(card_control_id(
            card,
            "chat-composer",
        ))),
    );
    run(
        &mut ui,
        &renderer,
        Box::new(operation::focusable::focus_previous::<()>()),
    );
    assert!(
        presses_plus(&press(&mut ui, &mut renderer)),
        "the first stop before the message field is its +; a control placed between them moves this stop"
    );
    run(
        &mut ui,
        &renderer,
        Box::new(operation::focusable::focus_previous::<()>()),
    );
    let messages = press(&mut ui, &mut renderer);
    assert!(
        matches!(messages.as_slice(), [message] if dismisses(message, target)),
        "the next is the notice's Dismiss, and Enter dismisses it: {:?}",
        messages
            .iter()
            .map(|message| format!("{message:?}"))
            .collect::<Vec<_>>()
    );
    run(
        &mut ui,
        &renderer,
        Box::new(operation::focusable::focus_next::<()>()),
    );
    assert!(
        presses_plus(&press(&mut ui, &mut renderer)),
        "Tab from Dismiss returns to the +"
    );
}

/// Home and End move the conversation from an empty message field, and the
/// cursor in one that holds a draft; with Ctrl, or Cmd on macOS, they move
/// the conversation all the same (#3189).
#[test]
fn home_and_end_leave_an_empty_message_field_for_the_conversation() {
    use iced::keyboard::{Event, Modifiers, key::Named};
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = super::super::tests::draft_chat_for_provider(&mut app, Provider::Codex);
    let Some(CardRuntime::Chat(runtime)) = app.cards.get(&card) else {
        panic!("draft chat");
    };
    let target = runtime.target;
    let captured = |app: &Cagents, key: Named, with: Modifiers| {
        let mut event = key_press(key);
        if let Event::KeyPressed { modifiers, .. } = &mut event {
            *modifiers = with;
        }
        key_control(
            app.chat_view(card),
            card_control_id(card, "chat-composer"),
            event,
        )
        .1
    };
    for key in [Named::Home, Named::End] {
        assert!(!captured(&app, key, Modifiers::empty()), "{key:?}");
    }
    app.chat_runtime_mut(target)
        .unwrap()
        .replace_draft(text_editor::Content::with_text("A draft"));
    for key in [Named::Home, Named::End] {
        assert!(captured(&app, key, Modifiers::empty()), "{key:?}");
    }
    assert!(!captured(&app, Named::Home, Modifiers::COMMAND));
}

/// A control of the chat, as the tests below walk past it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Stop {
    Copy,
    Link(String),
    Edit,
    Work,
    Composer,
    /// Another control.
    Other,
}

/// Shift+Tab goes up a finished exchange one control at a time and Tab comes
/// back down the same way, with a frame drawn after every step: a message's
/// Copy shows while it has the keyboard, which changes what the next step
/// finds.
#[test]
fn shift_tab_and_tab_step_through_an_answers_links_and_work() {
    use super::super::test_support::{a11y_nodes, said};
    use super::super::tests::{chat_runtime, live_app_for};
    use iced::advanced::{
        clipboard,
        widget::{Id, Operation, operation},
    };
    use iced::runtime::{UserInterface, user_interface::Cache};
    use iced_accessibility::{A11yId, IdEq, accesskit::Role};
    type Ui<'a> = UserInterface<'a, Message, cosmic::Theme, cosmic::Renderer>;

    /// Every focusable that has the keyboard, by its ID.
    #[derive(Default)]
    struct Focused(Vec<Option<Id>>);
    impl Operation for Focused {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn focusable(
            &mut self,
            id: Option<&Id>,
            _bounds: iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if state.is_focused() {
                self.0.push(id.cloned());
            }
        }
    }

    /// Moves focus as the app does, then draws a frame.
    fn step(ui: &mut Ui<'_>, renderer: &mut cosmic::Renderer, walk: Box<dyn Operation>) {
        let mut walk = walk;
        loop {
            ui.operate(renderer, walk.as_mut());
            match walk.finish() {
                operation::Outcome::Chain(next) => walk = next,
                _ => break,
            }
        }
        let _ = ui.update(
            &[iced::Event::Window(iced::window::Event::RedrawRequested(
                Instant::now(),
            ))],
            iced::mouse::Cursor::Unavailable,
            renderer,
            &mut clipboard::Null,
            &mut Vec::new(),
        );
    }

    /// The one control with the keyboard, and what it is.
    fn focused(ui: &mut Ui<'_>, renderer: &cosmic::Renderer, composer: &Id) -> (Id, Stop) {
        let mut focused = Focused::default();
        ui.operate(renderer, &mut focused);
        let [Some(id)] = focused.0.as_slice() else {
            panic!("one control has the keyboard, not {:?}", focused.0);
        };
        if IdEq::eq(&A11yId::from(id.clone()), &A11yId::from(composer.clone())) {
            return (id.clone(), Stop::Composer);
        }
        let tree = ui.a11y_nodes(iced::mouse::Cursor::Unavailable);
        let node = a11y_nodes(&tree)
            .find(|node| IdEq::eq(node.id(), &A11yId::from(id.clone())))
            .map(iced_accessibility::A11yNode::node);
        let name = node.and_then(|node| node.label()).unwrap_or_default();
        let stop = match node.map(|node| node.role()) {
            Some(Role::Link) => Stop::Link(name.to_owned()),
            _ if name == "Copy this message" => Stop::Copy,
            _ if name.starts_with("Review the edit to") => Stop::Edit,
            _ if node.and_then(|node| node.description()) == Some("Expand details") => Stop::Work,
            _ => Stop::Other,
        };
        (id.clone(), stop)
    }

    /// Steps from the composer to the work row, or back, and answers what it
    /// stopped at. The answer has a Copy of its own and one on the row that
    /// closes the exchange, one after the other.
    fn walk(
        ui: &mut Ui<'_>,
        renderer: &mut cosmic::Renderer,
        composer: &Id,
        back: bool,
        until: &Stop,
    ) -> Vec<Stop> {
        let (mut last, stop) = focused(ui, renderer, composer);
        let mut passed = vec![stop];
        for _ in 0..40 {
            step(
                ui,
                renderer,
                if back {
                    Box::new(operation::focusable::focus_previous::<()>())
                } else {
                    Box::new(operation::focusable::focus_next::<()>())
                },
            );
            let (id, stop) = focused(ui, renderer, composer);
            assert_ne!(id, last, "each press moves on: {passed:?}");
            last = id;
            if stop != Stop::Other && passed.last() != Some(&stop) {
                passed.push(stop.clone());
            }
            if stop == *until {
                return passed;
            }
        }
        panic!("never reached {until:?}: {passed:?}");
    }

    let (mut app, card, _) = live_app_for(Provider::Claude, Some("tab-walk"));
    let mut snapshot = (*chat_runtime(&app, card).snapshot).clone();
    snapshot.generation += 1;
    let worked = |id: &str, content| chat::Item {
        content,
        ..said(id, chat::Role::Assistant, "")
    };
    snapshot.items = [
        said("asked", chat::Role::User, "Fix the reader."),
        worked(
            "tests",
            ItemContent::Command {
                label: String::new(),
                command: "cargo test".into(),
                working_directory: "/project".into(),
                action: chat::CommandAction::Run,
                status: chat::ToolStatus::Succeeded,
                exit_code: Some(0),
                duration_ms: Some(3_000),
                output: "ok".into(),
            },
        ),
        worked(
            "edit",
            ItemContent::Changes {
                changes: vec![chat::FileChange {
                    path: "/project/src/reader.rs".into(),
                    kind: chat::ChangeKind::Updated,
                    diff: "@@ -1,1 +1,2 @@\n fn read() {}\n+fn wait() {}\n".into(),
                    lines: chat::LineOrigin::default(),
                    patch_too_large: false,
                }],
                status: chat::ToolStatus::Succeeded,
            },
        ),
        said(
            "answer",
            chat::Role::Assistant,
            "See [the first](https://example.com/1), [the second](https://example.com/2) \
             and [the third](https://example.com/3).",
        ),
    ]
    .map(Arc::new)
    .to_vec();
    show_chat_snapshot_for_test(&mut app, card, snapshot);

    let mut renderer = crate::app::tests::headless_renderer();
    let mut ui: Ui<'_> = UserInterface::build(
        app.card_view(card, true, false),
        iced::Size::new(720.0, 800.0),
        Cache::new(),
        &mut renderer,
    );
    let composer = card_control_id(card, "chat-composer");
    step(
        &mut ui,
        &mut renderer,
        Box::new(operation::focusable::focus::<()>(composer.clone())),
    );
    let link = |name: &str| Stop::Link(name.into());
    let mut stops = vec![
        Stop::Composer,
        Stop::Copy,
        link("the third"),
        link("the second"),
        link("the first"),
        Stop::Edit,
        Stop::Work,
    ];
    let up = walk(&mut ui, &mut renderer, &composer, true, &Stop::Work);
    assert_eq!(up, stops, "Shift+Tab");
    stops.reverse();
    let down = walk(&mut ui, &mut renderer, &composer, false, &Stop::Composer);
    assert_eq!(down, stops, "Tab");
}
