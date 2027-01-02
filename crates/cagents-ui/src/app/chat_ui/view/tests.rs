use super::plan::{PENDING_RING, PlanMarker, plan_step_row};
use super::*;
use crate::app::chat_ui::selection::tests::{ClipboardText, command};
use crate::app::chat_ui::test_support::{
    PlacedProse, PlacedTexts, Prose, Texts, TextsAndProse, a11y_nodes, button_bounds, centre,
    click, coded_key, laid_out, mount_focused, mounted_chat, operated, said, texts,
};
use crate::app::chat_ui::tests::chat_runtime;
use crate::app::dialog_ui::tests::{key_control, key_press};
use crate::chat::waiting_work::{For, Sender};

mod completion_choices;

/// `runtime` drawn `width` wide with `shortcuts`: settled, with no
/// account choice or offers, accepting drops and able to start fresh.
pub(super) fn view_with<'a>(
    runtime: &'a Runtime,
    shortcuts: &crate::settings::KeyboardShortcuts,
    width: f32,
) -> Element<'a, Message> {
    view_during(runtime, false, shortcuts, width)
}

/// [`view_with`] the pane in the middle of `transition`.
fn view_during<'a>(
    runtime: &'a Runtime,
    transition: impl Into<ViewTransition<'a>>,
    shortcuts: &crate::settings::KeyboardShortcuts,
    width: f32,
) -> Element<'a, Message> {
    runtime.view(
        None,
        transition,
        true,
        shortcuts,
        width,
        0.0,
        Place::default(),
        true,
        None,
        vec![],
        true,
    )
}

/// Presses at `start`, drags to `end`, releases and copies with Ctrl+C over
/// `element`, which must capture each event, laying it out within `limits`
/// again whenever an event asks. Returns what was copied.
fn drag_copy(
    element: &mut Element<'_, Message>,
    tree: &mut iced::advanced::widget::Tree,
    node: &mut iced::advanced::layout::Node,
    renderer: &cosmic::Renderer,
    limits: &iced::advanced::layout::Limits,
    (start, end): (iced::Point, iced::Point),
) -> String {
    use iced::mouse::{Button, Event as Mouse};
    let viewport = iced::Rectangle::with_size(limits.max());
    let mut clipboard = ClipboardText::default();
    for (event, pointer) in [
        (
            iced::Event::Mouse(Mouse::ButtonPressed(Button::Left)),
            start,
        ),
        (
            iced::Event::Mouse(Mouse::CursorMoved { position: end }),
            end,
        ),
        (iced::Event::Mouse(Mouse::ButtonReleased(Button::Left)), end),
        (command("c"), end),
    ] {
        let mut messages = Vec::new();
        let mut shell = iced::advanced::Shell::new(&mut messages);
        element.as_widget_mut().update(
            tree,
            &event,
            iced::advanced::Layout::new(node),
            iced::mouse::Cursor::Available(pointer),
            renderer,
            &mut clipboard,
            &mut shell,
            &viewport,
        );
        assert!(shell.is_event_captured());
        if shell.is_layout_invalid() {
            *node = element.as_widget_mut().layout(tree, renderer, limits);
        }
    }
    clipboard.0
}

#[test]
fn scroll_aliases_reuse_streamed_ids_and_follow_paged_items() {
    use crate::app::chat_ui::tests::{publish_runtime, subagent};

    let prompt = message("question", chat::Role::User, "Check the build", false, 1);
    let mut answer = message("answer", chat::Role::Assistant, "The build", false, 2);
    let (mut runtime, handle) = frame_cost::live_runtime(&[prompt, answer.clone()]);
    let initial = runtime.scroll_aliases(None);

    let ItemContent::Text { text, .. } = &mut answer.content else {
        unreachable!("the fixture answer is text");
    };
    text.push_str(" is still running.");
    publish_runtime(&mut runtime, &handle, |snapshot| {
        snapshot.items[1] = Arc::new(answer.clone());
    });
    preparation::drain_fixture(&mut runtime);
    assert!(std::rc::Rc::ptr_eq(&initial, &runtime.scroll_aliases(None)));

    publish_runtime(&mut runtime, &handle, |snapshot| {
        snapshot.subagents = vec![subagent(
            "reviewer",
            chat::ToolStatus::Succeeded,
            ["earlier", "later"]
                .into_iter()
                .map(|id| Arc::new(message(id, chat::Role::Assistant, id, false, 3)))
                .collect(),
        )];
    });
    runtime.selected_subagent = Some("reviewer".into());
    let child = runtime.scroll_aliases(runtime.snapshot.subagents.first());
    assert!(!std::rc::Rc::ptr_eq(&initial, &child));
    let parent_turns = runtime.turns.stamp();

    publish_runtime(&mut runtime, &handle, |snapshot| {
        snapshot.subagents[0].items.reverse();
    });
    assert_eq!(runtime.turns.stamp(), parent_turns);
    let reordered = runtime.scroll_aliases(runtime.snapshot.subagents.first());
    assert!(!std::rc::Rc::ptr_eq(&child, &reordered));
    assert_eq!(
        reordered.item_names().collect::<Vec<_>>(),
        ["later", "earlier"]
    );
}

#[test]
fn refused_draft_offers_retry_when_the_workspace_writer_returns() {
    use iced::advanced::Layout;
    use iced::mouse::Cursor;

    let mut app = crate::app::tests::context_inspector_test_app(true);
    let session = chat::Session {
        id: crate::model::TerminalId::new(),
        launch: chat::Launch {
            provider: Provider::Claude,
            recipe: crate::model::LaunchRecipe::shell(PathBuf::from("/project")).unwrap(),
            session_id: None,
            draft_model: None,
        },
        proof: None,
        terminal: None,
        owned_codex_listener: None,
        native_continuity: chat::NativeContinuity::ReconnectOnly,
    };
    let scope = crate::workspace_model::views::Scope::Channel(crate::model::ChannelId::new());
    let text = "Keep this message for Retry";
    let mut draft = Runtime::draft(
        Target {
            card: CardId::new(),
            generation: 0,
        },
        session,
        Snapshot::default(),
        true,
        crate::settings::SyntaxTheme::default(),
    );
    draft.composer = text_editor::Content::with_text(text).into();
    draft.view_refused = Some(scope.clone());
    let target = mount_focused(&mut app, draft);
    app.shared_views
        .seed_failures
        .insert(scope.clone(), "Seed refused".into());
    app.set_workspace_reopening(Some(
        crate::app::shared_views::WorkspaceReopening::Unverified,
    ));

    let renderer = crate::app::tests::headless_renderer();
    let viewport = iced::Rectangle::with_size(iced::Size::new(700.0, 800.0));
    let mut view = app.chat_view(target.card);
    assert!(
        texts(&mut view, viewport.size())
            .iter()
            .any(|text| text == WAITING_FOR_WORKSPACE)
    );
    let (tree, node) = laid_out(&mut view, &renderer, viewport.size());
    let accessible = view
        .as_widget()
        .a11y_nodes(Layout::new(&node), &tree, Cursor::Unavailable);
    assert!(button_bounds(&accessible, "Try again").is_none());
    assert!(!app.can_retry_view_seeds());
    drop(view);

    drop(app.handle_chat_ui(Action::RetryRefusedView(target)));
    let held = chat_runtime(&app, target.card);
    assert_eq!(held.view_refused.as_ref(), Some(&scope));
    assert_eq!(held.composer.text(), text);
    assert!(app.shared_views.seed_failures.contains_key(&scope));

    app.set_workspace_reopening(None);
    assert!(app.can_retry_view_seeds());
    let mut view = app.chat_view(target.card);
    let (mut tree, node) = laid_out(&mut view, &renderer, viewport.size());
    let accessible = view
        .as_widget()
        .a11y_nodes(Layout::new(&node), &tree, Cursor::Unavailable);
    let retry =
        button_bounds(&accessible, "Try again").expect("the writable pane offers Try again again");
    let mut messages = vec![];
    click(
        &mut view,
        &mut tree,
        Layout::new(&node),
        &renderer,
        Cursor::Available(centre(retry)),
        &viewport,
        &mut messages,
    );
    assert!(messages.iter().any(|message| matches!(message,
        Message::ChatUi(Action::RetryRefusedView(found)) if *found == target)));
}

#[test]
fn draft_send_shares_the_workspace_hold_between_the_view_and_dispatch() {
    let mut app = crate::app::tests::context_inspector_test_app(true);
    let session = chat::Session {
        id: crate::model::TerminalId::new(),
        launch: chat::Launch {
            provider: Provider::Claude,
            recipe: crate::model::LaunchRecipe::shell(PathBuf::from("/project")).unwrap(),
            session_id: None,
            draft_model: None,
        },
        proof: None,
        terminal: None,
        owned_codex_listener: None,
        native_continuity: chat::NativeContinuity::ReconnectOnly,
    };
    let source = session.clone();
    let mut draft = Runtime::draft(
        Target {
            card: CardId::new(),
            generation: 0,
        },
        session,
        Snapshot::default(),
        true,
        crate::settings::SyntaxTheme::default(),
    );
    let original = "/review Keep this first message";
    draft.composer = text_editor::Content::with_text("/rev Keep this first message").into();
    Arc::make_mut(&mut draft.snapshot).skills = vec![chat::Skill {
        name: "review".into(),
        invocation: "$review".into(),
        description: String::new(),
    }];
    let target = mount_focused(&mut app, draft);
    app.settings.chat_enter_sends = true;
    completion_choices::move_caret(&mut app, target, 4);
    let enter = completion_choices::drawn_action(
        &app,
        target,
        Some((keyboard::key::Named::Enter, keyboard::key::Code::Enter)),
    );
    assert!(
        matches!(&enter, Action::Complete(_, choice, Some(otherwise))
        if choice.insertion == "$review" && matches!(**otherwise, Action::Submit(_, PromptMode::Send)))
    );
    completion_choices::type_text(&mut app, target, "iew");
    app.set_workspace_reopening(Some(
        crate::app::shared_views::WorkspaceReopening::Unverified,
    ));

    let size = iced::Size::new(700.0, 800.0);
    let mut view = app.chat_view(target.card);
    assert!(
        texts(&mut view, size)
            .iter()
            .any(|text| text == WAITING_FOR_WORKSPACE)
    );
    drop(view);
    drop(app.handle_chat_ui(enter));
    assert_eq!(
        chat_runtime(&app, target.card).composer_note(),
        Some(WORKSPACE_REFUSAL)
    );
    drop(app.handle_chat_ui(Action::SubmitControl(target, PromptMode::Send)));
    drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
    let draft = chat_runtime(&app, target.card);
    assert_eq!(draft.composer.text(), original);
    // Said where Send was pressed.
    assert_eq!(draft.composer_note(), Some(WORKSPACE_REFUSAL));
    assert_eq!(draft.session, source);
    assert!(draft.workspace_holds_submission(true));
    assert!(draft.queued.is_none());
    assert!(!app.chat_ui.draft_checkpoints.contains_key(&target.card));

    for command in ["/resume", "/btw why?"] {
        let draft = app.chat_runtime_mut(target).unwrap();
        draft.composer = text_editor::Content::with_text(command).into();
        assert!(!draft.workspace_holds_submission(true));
    }
    app.chat_runtime_mut(target).unwrap().composer =
        text_editor::Content::with_text(original).into();
    app.set_workspace_reopening(None);
    assert!(!chat_runtime(&app, target.card).workspace_holds_submission(false));
    assert!(
        !texts(&mut app.chat_view(target.card), size)
            .iter()
            .any(|text| text == WAITING_FOR_WORKSPACE)
    );
}

/// While the shared workspace is held, a control that would start or change
/// a conversation says so in its pane, where it was pressed, rather than in
/// the status bar.
#[test]
fn a_workspace_hold_answers_session_controls_in_the_pane() {
    let (mut app, target, _handle) = mounted_chat(&[]);
    app.chat_runtime_mut(target).unwrap().disconnected = true;
    app.set_workspace_reopening(Some(
        crate::app::shared_views::WorkspaceReopening::Unverified,
    ));
    for action in [Action::Reconnect(target), Action::SendAgain(target)] {
        app.status = None;
        drop(app.handle_chat_ui(action));
        assert_eq!(
            chat_runtime(&app, target.card).composer_note(),
            Some(WORKSPACE_HOLDS_START)
        );
        assert!(app.status.is_none());
    }

    let session = chat::Session {
        id: crate::model::TerminalId::new(),
        launch: chat::Launch {
            provider: Provider::Claude,
            recipe: crate::model::LaunchRecipe::shell(PathBuf::from("/project")).unwrap(),
            session_id: None,
            draft_model: None,
        },
        proof: None,
        terminal: None,
        owned_codex_listener: None,
        native_continuity: chat::NativeContinuity::ReconnectOnly,
    };
    let draft = Runtime::draft(
        Target {
            card: CardId::new(),
            generation: 0,
        },
        session,
        Snapshot::default(),
        true,
        crate::settings::SyntaxTheme::default(),
    );
    let target = mount_focused(&mut app, draft);
    // A draft another window may host is the workspace's to change.
    app.shared_views.attached.insert(target.card);
    app.status = None;
    drop(app.handle_chat_ui(Action::DraftModel(
        target,
        Provider::Claude,
        Some("opus".into()),
    )));
    assert_eq!(
        chat_runtime(&app, target.card).composer_note(),
        Some(WORKSPACE_HOLDS_CHANGE)
    );
    assert!(app.status.is_none());
}

#[test]
fn an_admitted_chat_start_receipt_waits_for_the_workspace_to_settle_once() {
    let (mut app, target, _handle) = mounted_chat(&[]);
    let session = chat_runtime(&app, target.card).session.clone();
    drop(app.start_chat(target.card, session, chat::Intent::Restore, None, false));
    let attempt = app.chat_ui.attempt(target.card).unwrap().target;
    let receipt = Ready(Arc::new(Mutex::new(Some(Err(chat::StartFailure::retry(
        "The test peer closed",
    ))))));
    app.set_workspace_reopening(Some(
        crate::app::shared_views::WorkspaceReopening::Unverified,
    ));
    drop(app.handle_chat_ui(Action::Ready(attempt, receipt.clone())));
    assert_eq!(
        app.chat_ui
            .attempt(target.card)
            .map(|pending| pending.target),
        Some(attempt)
    );
    assert!(receipt.0.lock().unwrap().is_some());
    assert!(app.waiting_workspace_chat_transition(target.card));

    app.set_workspace_reopening(None);
    drop(app.resume_workspace_chat_transitions());
    assert!(receipt.0.lock().unwrap().is_none());
    assert!(!app.waiting_workspace_chat_transition(target.card));
    assert_eq!(app.resume_workspace_chat_transitions().units(), 0);
}

#[test]
fn a_held_restore_receipt_cannot_retire_an_actor_after_registry_replacement() {
    let (mut app, target, handle) = mounted_chat(&[]);
    let session = chat_runtime(&app, target.card).session.clone();
    drop(app.start_chat(
        target.card,
        session.clone(),
        chat::Intent::Restore,
        None,
        false,
    ));
    let attempt = app.chat_ui.attempt(target.card).unwrap().target;
    let receipt = Ready(Arc::new(Mutex::new(Some(Ok(handle)))));
    app.set_workspace_reopening(Some(
        crate::app::shared_views::WorkspaceReopening::Unverified,
    ));
    drop(app.handle_chat_ui(Action::Ready(attempt, receipt.clone())));
    app.workspace_model.identity = uuid::Uuid::new_v4();
    app.set_workspace_reopening(None);

    drop(app.resume_workspace_chat_transitions());
    assert!(receipt.0.lock().unwrap().is_none());
    assert!(app.chat_ui.retiring.is_empty());
    assert!(!app.chat_ui.abandoned.contains_key(&attempt));
    assert_eq!(
        app.card_state(target.card).unwrap().kind,
        CardKind::Chat(session)
    );
}

#[test]
fn a_provider_fork_receipt_places_its_pane_once_when_writable() {
    for stale in [false, true] {
        let (mut app, target, _handle) = mounted_chat(&[]);
        let mut fork = chat_runtime(&app, target.card).session.clone();
        fork.id = TerminalId::new();
        fork.proof = None;
        fork.launch.session_id = Some("fixture-fork".into());
        let count = |app: &Cagents| {
            app.durable
                .cards
                .iter()
                .filter(
                    |card| matches!(&card.kind, CardKind::Chat(session) if session.id == fork.id),
                )
                .count()
        };
        app.set_workspace_reopening(Some(
            crate::app::shared_views::WorkspaceReopening::Unverified,
        ));
        drop(app.place_chat_fork(target, fork.clone()));
        assert_eq!(count(&app), 0);
        assert_eq!(app.chat_ui.held_workspace_forks.len(), 1);

        if stale {
            let CardKind::Chat(current) = &mut app.card_state_mut(target.card).unwrap().kind else {
                panic!("expected the original chat");
            };
            current.launch.session_id = Some("other chat".into());
        }
        app.set_workspace_reopening(None);
        drop(app.resume_workspace_chat_transitions());
        assert_eq!(count(&app), usize::from(!stale));
        drop(app.resume_workspace_chat_transitions());
        assert_eq!(count(&app), usize::from(!stale));
    }
}

#[test]
fn stopped_chat_waits_to_reopen_and_keeps_close_available() {
    let (mut app, target, _handle) = mounted_chat(&[]);
    app.chat_runtime_mut(target).unwrap().start_blocked =
        Some(blocked_recovery::Reopen::UpdateStopped);
    let size = iced::Size::new(700.0, 800.0);
    for waiting in [true, false] {
        app.set_workspace_reopening(
            waiting.then_some(crate::app::shared_views::WorkspaceReopening::Unverified),
        );
        let mut view = app.chat_view(target.card);
        let renderer = crate::app::tests::headless_renderer();
        let (tree, node) = laid_out(&mut view, &renderer, size);
        let nodes = view.as_widget().a11y_nodes(
            iced::advanced::Layout::new(&node),
            &tree,
            iced::mouse::Cursor::Unavailable,
        );
        assert!(button_bounds(&nodes, "Close").is_some());
        assert_eq!(
            button_bounds(&nodes, blocked_recovery::REOPEN_LABEL).is_some(),
            !waiting
        );
    }
}

/// [`view_with`] the default shortcuts.
pub(super) fn view_at(runtime: &Runtime, width: f32) -> Element<'_, Message> {
    view_with(runtime, &Default::default(), width)
}

/// [`view_with`] the chat mounted in `target`'s card, with `app`'s shortcuts
/// and the change the pane is in the middle of.
pub(super) fn card_view(app: &Cagents, target: Target, width: f32) -> Element<'_, Message> {
    view_during(
        chat_runtime(app, target.card),
        app.chat_pane_transition(target.card),
        &app.settings.keyboard_shortcuts,
        width,
    )
}

/// The composer's scrolled draft, its fade, caret and selection stop on
/// the first whole device row inside its border, at the composer's own
/// inset, border and reach, wherever it lands and at any scale (#2824).
/// Reaching the whole inset would take in the antialiased border's rows.
#[test]
fn composer_text_reach_stops_inside_its_border() {
    let padding = composer_editor_padding();
    let reach = (composer_text_reach(), composer_text_reach());
    // The editor itself is borderless, as the border is the composer's, but
    // for its focus ring in a high-contrast theme.
    let own_borders = [cosmic::Theme::dark(), cosmic::Theme::dark_hc()].map(|theme| {
        composer_editor_style(
            &theme,
            iced::widget::text_editor::Status::Focused { is_hovered: false },
        )
        .border
        .width
    });
    assert_eq!(own_borders, [0.0, design::BORDER_WIDTH]);
    let scales = [0.8, 1.0, 1.25, 1.5, 1.75, 2.0, 3.0];
    for (scale, own_border) in scales
        .into_iter()
        .flat_map(|scale| own_borders.map(|border| (scale, border)))
    {
        for top in [0.0, 573.73, 580.4, 580.5, 611.15, 777.95] {
            let bounds = iced::Rectangle {
                x: 326.3,
                y: top,
                width: 720.0,
                height: 12.0 * composer_line_height() + 2.0 * composer_inset_y(),
            };
            let (drawn, depth) = crate::ui_controls::field::padding_fade_geometry(
                bounds, padding, reach, own_border, reach, None, scale,
            );
            let context = format!("border {own_border}, scale {scale}, top {top}: {drawn:?}");
            let border_top = ((bounds.y + design::BORDER_WIDTH) * scale).ceil();
            let border_bottom = ((bounds.y + bounds.height - design::BORDER_WIDTH) * scale).floor();
            let drawn_top = (drawn.y * scale).round();
            let drawn_bottom = ((drawn.y + drawn.height) * scale).round();
            assert!(drawn_top >= border_top, "{context}");
            assert!(drawn_bottom <= border_bottom, "{context}");
            // The band is not given up: it reaches the first row inside.
            assert!(drawn_top - border_top <= 1.0, "{context}");
            assert!(border_bottom - drawn_bottom <= 1.0, "{context}");
            assert!(depth.0 > 0.0 && depth.1 > 0.0, "{context}");
        }
    }
}

/// A draft in larger text gets more room than one at the default size only up
/// to its share of the pane, and the default keeps its lines in any pane.
#[test]
fn a_long_draft_in_large_text_leaves_the_transcript_its_room() {
    let default = composer_lines_ceiling(design::TEXT_TRANSCRIPT);
    for pane in [300.0, 600.0, 900.0, 1400.0, f32::INFINITY] {
        assert_eq!(composer_ceiling(design::TEXT_TRANSCRIPT, pane), default);
    }
    assert!(composer_lines_ceiling(40.0) > 670.0);
    assert_eq!(composer_ceiling(40.0, 900.0), 900.0 * COMPOSER_SHARE);
    assert_eq!(composer_ceiling(40.0, 300.0), default);
    // Smaller text still stops at its lines.
    assert!(composer_ceiling(8.0, 900.0) < default);
}

/// The caret alone marks the composer's focus, except in a high-contrast
/// theme, which rings the draft in full ink while it has the keyboard and
/// only then (#11494).
#[test]
fn only_high_contrast_rings_the_focused_composer() {
    use iced::widget::text_editor::Status;
    let focused = [
        Status::Focused { is_hovered: false },
        Status::Focused { is_hovered: true },
    ];
    let resting = [Status::Active, Status::Hovered];
    for theme in [cosmic::Theme::dark(), cosmic::Theme::light()] {
        for status in focused.into_iter().chain(resting) {
            let border = composer_editor_style(&theme, status).border;
            assert_eq!(border, iced::Border::default(), "{status:?}");
        }
    }
    for theme in [cosmic::Theme::dark_hc(), cosmic::Theme::light_hc()] {
        for status in focused {
            let border = composer_editor_style(&theme, status).border;
            assert_eq!(border.width, design::BORDER_WIDTH, "{status:?}");
            assert_eq!(border.color, design::field_edge_focused(&theme));
            assert_ne!(border.color, design::hairline(&theme));
        }
        for status in resting {
            let border = composer_editor_style(&theme, status).border;
            assert_eq!(border, iced::Border::default(), "{status:?}");
        }
    }
}

#[test]
fn attachment_refusal_is_an_inline_composer_notice_with_only_dismiss() {
    use iced::advanced::{Layout, layout, mouse, widget::Tree};
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let notice = "Codex can attach only images";
    runtime.note_attempt(notice);
    assert!(runtime.attachments.is_empty());
    assert!(runtime.error.is_none());
    let target = runtime.target;
    let renderer = crate::app::tests::headless_renderer();
    let mut element = view_at(&runtime, 600.0);
    let mut tree = Tree::new(element.as_widget());
    let viewport = iced::Rectangle::with_size(iced::Size::new(600.0, 800.0));
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, viewport.size()),
    );
    let texts = operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        PlacedTexts::default(),
    );
    let notices: Vec<_> = texts.0.iter().filter(|(text, _)| text == notice).collect();
    assert_eq!(
        notices.len(),
        1,
        "notice renders with no staged attachments"
    );
    assert!(
        runtime.failure_ui.incidents.is_empty(),
        "attachment refusal does not render a failure notice"
    );
    let accessible =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    let buttons: Vec<_> = a11y_nodes(&accessible)
        .filter(|node| node.node().role() == iced_accessibility::accesskit::Role::Button)
        .collect();
    assert!(
        buttons
            .iter()
            .all(|node| !matches!(node.node().label(), Some("Details" | "Copy details"))),
        "attachment refusal has no diagnostic controls"
    );
    let _ = buttons
        .iter()
        .find(|node| node.node().label() == Some("Dismiss"))
        .expect("inline notice has a dismiss button")
        .node()
        .bounds()
        .unwrap();
    drop(element);
    // The full pane also publishes the editor's focus action on a click.
    // Mount the notice itself to pin its button's exact dispatch contract.
    let mut element = runtime.composer_note_view(None, true).unwrap();
    let (mut tree, node) = laid_out(&mut element, &renderer, viewport.size());
    let accessible =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    let dismiss = button_bounds(&accessible, "Dismiss")
        .expect("the mounted notice has its native dismiss button");
    let cursor = mouse::Cursor::Available(centre(dismiss));
    let mut messages = vec![];
    click(
        &mut element,
        &mut tree,
        Layout::new(&node),
        &renderer,
        cursor,
        &viewport,
        &mut messages,
    );
    assert!(
        matches!(messages.as_slice(), [Message::ChatUi(Action::DismissComposerNote(found))]
            if *found == target),
        "dismiss targets this runtime: {messages:?}"
    );
}

#[test]
fn the_antigravity_composer_note_offers_to_copy_the_draft_to_a_new_chat() {
    use iced::advanced::{Layout, mouse};

    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    runtime.note_attempt(ANTIGRAVITY_NEW_CHAT_NOTE);
    let renderer = crate::app::tests::headless_renderer();
    let viewport = iced::Rectangle::with_size(iced::Size::new(360.0, 800.0));
    let mut element = runtime.composer_note_view(None, true).unwrap();
    let (mut tree, node) = laid_out(&mut element, &renderer, viewport.size());
    let accessible =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    let copy = button_bounds(&accessible, "Copy draft to new chat")
        .expect("copying to a new chat is the available action");
    let mut messages = vec![];
    click(
        &mut element,
        &mut tree,
        Layout::new(&node),
        &renderer,
        mouse::Cursor::Available(centre(copy)),
        &viewport,
        &mut messages,
    );
    assert!(
        matches!(messages.as_slice(), [Message::ChatUi(Action::NewChatOnAvailableAccount(target))]
        if *target == runtime.target)
    );

    let mut element = runtime.composer_note_view(None, false).unwrap();
    let (tree, node) = laid_out(&mut element, &renderer, viewport.size());
    let accessible =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    assert!(button_bounds(&accessible, "Copy draft to new chat").is_none());
}

#[test]
fn the_missing_provider_composer_note_offers_install_or_open_accounts() {
    use iced::advanced::{Layout, mouse};

    let (runtime, _handle) = frame_cost::live_runtime(&[]);
    let renderer = crate::app::tests::headless_renderer();
    let viewport = iced::Rectangle::with_size(iced::Size::new(520.0, 800.0));
    let text = "Claude Code isn't installed on this computer. Install it to start this chat.";

    let mut element = runtime
        .composer_note_view(
            Some(ProviderNote {
                text: text.into(),
                action: MissingCliAction::Install { installing: false },
            }),
            true,
        )
        .unwrap();
    let (mut tree, node) = laid_out(&mut element, &renderer, viewport.size());
    let accessible =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    let install = button_bounds(&accessible, "Install Claude Code")
        .expect("local missing-CLI draft note offers Install");
    let mut messages = vec![];
    click(
        &mut element,
        &mut tree,
        Layout::new(&node),
        &renderer,
        mouse::Cursor::Available(centre(install)),
        &viewport,
        &mut messages,
    );
    assert!(
        matches!(
            messages.as_slice(),
            [Message::AccountUi(crate::app::account_ui::Action::Install(
                Provider::Claude
            ))]
        ),
        "install button triggers account install: {messages:?}"
    );

    let mut element = runtime
        .composer_note_view(
            Some(ProviderNote {
                text: text.into(),
                action: MissingCliAction::Install { installing: true },
            }),
            true,
        )
        .unwrap();
    let (tree, node) = laid_out(&mut element, &renderer, viewport.size());
    let accessible =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    assert!(
        button_bounds(&accessible, "Installing…").is_some(),
        "in-progress install labels the draft note button as Installing…"
    );

    let mut element = runtime
        .composer_note_view(
            Some(ProviderNote {
                text: "Claude Code isn't installed on fw16. Install it there to start this chat."
                    .into(),
                action: MissingCliAction::OpenAccounts,
            }),
            true,
        )
        .unwrap();
    let (mut tree, node) = laid_out(&mut element, &renderer, viewport.size());
    let accessible =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    let accounts = button_bounds(&accessible, "Open Accounts")
        .expect("remote missing-CLI draft note offers Open Accounts");
    let mut messages = vec![];
    click(
        &mut element,
        &mut tree,
        Layout::new(&node),
        &renderer,
        mouse::Cursor::Available(centre(accounts)),
        &viewport,
        &mut messages,
    );
    assert!(
        matches!(
            messages.as_slice(),
            [Message::AccountUi(crate::app::account_ui::Action::OpenPane)]
        ),
        "accounts button opens Accounts pane: {messages:?}"
    );
}

#[test]
fn missing_cli_controls_stay_visible_while_waiting_for_account_home_or_workspace() {
    use iced::advanced::{Layout, mouse};

    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    runtime.replace_draft(text_editor::Content::with_text("Keep this draft"));
    let message = "Claude Code isn't installed on this computer. Install it, then try again.";
    runtime.error = Some(message.into());
    runtime.missing_cli_failure = Some((Provider::Claude, message.into()));
    runtime.refresh_failure_ui();

    assert_eq!(runtime.missing_cli_provider(), Some(Provider::Claude));
    assert_eq!(runtime.failure_ui.incidents.len(), 1);
    assert!(
        runtime.failure_ui.incidents[0].active_recovery,
        "missing-CLI controls disclose the local error so the transcript leaves it out"
    );

    let renderer = crate::app::tests::headless_renderer();
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let viewport = iced::Rectangle::with_size(iced::Size::new(640.0, 800.0));
    let view = |waiting_for_account_home: bool,
                waiting_for_workspace: bool,
                missing_cli_action: MissingCliAction| {
        runtime.view_with_resets(
            None,
            false,
            true,
            crate::settings::default_context_usage_display(),
            crate::settings::ComposerStatusBar::default(),
            &shortcuts,
            viewport.width,
            viewport.height,
            0.0,
            Place::default(),
            true,
            None,
            vec![],
            None,
            None,
            true,
            None,
            missing_cli_action,
            waiting_for_account_home,
            waiting_for_workspace,
            None,
            true,
            None,
            Vec::new(),
            None,
            1.0,
            None,
        )
    };

    // Waiting for an Antigravity account home still keeps the missing-CLI
    // error and its install action visible, without offering a blocked retry.
    let mut element = view(true, false, MissingCliAction::Install { installing: false });
    let (mut tree, node) = laid_out(&mut element, &renderer, viewport.size());
    let accessible =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    let drawn = operated(&mut element, &mut tree, &node, &renderer, Texts::default()).0;
    assert_eq!(
        drawn.iter().filter(|line| line.as_str() == message).count(),
        1,
        "missing-CLI error must appear once while waiting for account home: {drawn:?}"
    );
    assert!(
        button_bounds(&accessible, "Try again").is_none(),
        "blocked retry stays hidden while waiting for account home"
    );
    let install = button_bounds(&accessible, "Install Claude Code")
        .expect("install action remains available while waiting for account home");
    let mut messages = vec![];
    click(
        &mut element,
        &mut tree,
        Layout::new(&node),
        &renderer,
        mouse::Cursor::Available(centre(install)),
        &viewport,
        &mut messages,
    );
    // A press anywhere else lets go of what is selected in the composer.
    messages.retain(|message| {
        !matches!(
            message,
            Message::ChatUi(Action::Composer(_, text_editor::Action::ClearSelection))
        )
    });
    assert!(
        matches!(
            messages.as_slice(),
            [Message::AccountUi(crate::app::account_ui::Action::Install(
                Provider::Claude
            ))]
        ),
        "install button still triggers account install: {messages:?}"
    );

    // Even after Accounts detects the CLI as installed, waiting for the
    // account home still keeps the error visible without a blocked retry.
    let mut element = view(true, false, MissingCliAction::Installed);
    let (mut tree, node) = laid_out(&mut element, &renderer, viewport.size());
    let accessible =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    let drawn = operated(&mut element, &mut tree, &node, &renderer, Texts::default()).0;
    assert_eq!(
        drawn.iter().filter(|line| line.as_str() == message).count(),
        1,
        "missing-CLI error stays visible once installed while waiting for account home: {drawn:?}"
    );
    assert!(button_bounds(&accessible, "Open Accounts").is_some());
    assert!(button_bounds(&accessible, "Try again").is_none());

    // Waiting for a workspace keeps the missing-CLI error and install action
    // visible while replacing Retry with the workspace wait notice.
    let mut element = view(false, true, MissingCliAction::Install { installing: false });
    let (mut tree, node) = laid_out(&mut element, &renderer, viewport.size());
    let accessible =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    let drawn = operated(&mut element, &mut tree, &node, &renderer, Texts::default()).0;
    assert_eq!(
        drawn.iter().filter(|line| line.as_str() == message).count(),
        1,
        "missing-CLI error stays visible while waiting for workspace: {drawn:?}"
    );
    assert!(
        drawn.iter().any(|line| line == WAITING_FOR_WORKSPACE),
        "workspace wait caption replaces Try again: {drawn:?}"
    );
    assert!(button_bounds(&accessible, "Install Claude Code").is_some());
    assert!(button_bounds(&accessible, "Try again").is_none());

    // Outside those holds, normal missing-CLI controls offer Install and Try
    // again without duplicating the error text in the transcript (#10711).
    let mut element = view(
        false,
        false,
        MissingCliAction::Install { installing: false },
    );
    let (mut tree, node) = laid_out(&mut element, &renderer, viewport.size());
    let accessible =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    let drawn = operated(&mut element, &mut tree, &node, &renderer, Texts::default()).0;
    assert_eq!(
        drawn.iter().filter(|line| line.as_str() == message).count(),
        1,
        "normal missing-CLI view renders the error once without transcript duplication: {drawn:?}"
    );
    assert!(button_bounds(&accessible, "Install Claude Code").is_some());
    assert!(button_bounds(&accessible, "Try again").is_some());
}

#[test]
fn missing_cli_error_returns_to_transcript_when_closed_elsewhere() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let message = "Claude Code isn't installed on this computer. Install it, then try again.";
    runtime.error = Some(message.into());
    runtime.missing_cli_failure = Some((Provider::Claude, message.into()));
    runtime.refresh_failure_ui();
    assert!(runtime.failure_ui.incidents[0].active_recovery);

    runtime.closed_elsewhere = true;
    assert!(runtime.reconcile_failure_ui());
    assert_eq!(runtime.missing_cli_provider(), None);
    assert_eq!(runtime.failure_ui.incidents.len(), 1);
    assert!(!runtime.failure_ui.incidents[0].active_recovery);

    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let mut element = runtime.view_with_resets(
        None,
        false,
        true,
        crate::settings::default_context_usage_display(),
        crate::settings::ComposerStatusBar::default(),
        &shortcuts,
        640.0,
        800.0,
        0.0,
        Place::default(),
        true,
        None,
        vec![],
        None,
        None,
        true,
        None,
        MissingCliAction::Install { installing: false },
        false,
        false,
        None,
        true,
        None,
        Vec::new(),
        None,
        1.0,
        None,
    );
    let drawn = texts(&mut element, iced::Size::new(640.0, 800.0));
    assert!(
        drawn.iter().any(|line| line.contains(message)),
        "closed-elsewhere transcript keeps the missing-CLI error visible: {drawn:?}"
    );
}

type TextState = iced::advanced::widget::text::State<
    <cosmic::Renderer as iced::advanced::text::Renderer>::Paragraph,
>;

/// The first text widget's state in `tree`, depth first.
fn text_paragraph(tree: &iced::advanced::widget::Tree) -> Option<&TextState> {
    if tree.tag == iced::advanced::widget::tree::Tag::of::<TextState>() {
        return Some(tree.state.downcast_ref::<TextState>());
    }
    tree.children.iter().find_map(text_paragraph)
}

#[test]
fn the_full_attachment_refusal_wraps_clear_of_dismiss_in_a_narrow_row() {
    use iced::advanced::{Layout, mouse};

    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let notice = "This chat can attach only images (PNG, JPEG, GIF or WebP). Paste the contents of other files into your message instead.";
    runtime.note_attempt(notice);
    let renderer = crate::app::tests::headless_renderer();
    let mut element = runtime.composer_note_view(None, true).unwrap();
    let (tree, node) = laid_out(&mut element, &renderer, iced::Size::new(360.0, 800.0));
    // The note is a surface around a row of its icon, text and Dismiss.
    let surface = Layout::new(&node);
    let row = surface.children().next().unwrap();
    let row_bounds = row.bounds();
    let text = row.children().nth(1).unwrap().bounds();
    let paragraph = text_paragraph(&tree).expect("the note's text");
    assert_eq!(paragraph.content(), notice);
    // The text widget's allocated width is clamped even without wrapping;
    // check the shaped content as well to catch text drawn past that width.
    let text_bounds = iced::Rectangle::new(text.position(), paragraph.min_bounds());
    let accessible = element
        .as_widget()
        .a11y_nodes(surface, &tree, mouse::Cursor::Unavailable);
    let dismiss = button_bounds(&accessible, "Dismiss")
        .expect("the notice retains its dismiss button at narrow widths");
    assert!((surface.bounds().width - 360.0).abs() < 0.1);
    assert!(
        text_bounds.x >= row_bounds.x
            && text_bounds.x + text_bounds.width <= row_bounds.x + row_bounds.width
            && text_bounds.y >= row_bounds.y
            && text_bounds.y + text_bounds.height <= row_bounds.y + row_bounds.height + 0.1,
        "full refusal stays inside the narrow row: text={text_bounds:?}, row={row_bounds:?}"
    );
    assert!(
        f64::from(text_bounds.x + text_bounds.width + step::GAP_S) <= dismiss.x0 + 0.1,
        "full refusal clears Dismiss: text={text_bounds:?}, dismiss={dismiss:?}"
    );
    assert!(
        (dismiss.x1 - f64::from(row_bounds.x + row_bounds.width)).abs() < 0.1,
        "Dismiss stays at the row's end: {dismiss:?}"
    );
    assert!(
        text_bounds.height > (dismiss.y1 - dismiss.y0) as f32,
        "the full refusal uses multiple lines at 360 px: {text_bounds:?}"
    );
}

/// A copy's refusal stays on its control's one line in a narrow pane, so it
/// never draws over the text it was copying: it fades at its slot's end and
/// the tooltip has all of it.
#[test]
fn a_copy_refusal_keeps_to_one_line_beside_its_control() {
    use iced::advanced::{Layout, layout, widget::Tree};

    let (runtime, _handle) = frame_cost::live_runtime(&[]);
    let refusal = super::text_copy::CopyState::Refused(chat::TEXT_COPY_UNAVAILABLE.into());
    let renderer = crate::app::tests::headless_renderer();
    let mut element: Element<'_, Message> = widget::row::with_children(vec![
        small_icon(
            Icon::Warning,
            "Copy again",
            Action::DismissComposerNote(runtime.target),
        ),
        refusal.said().unwrap(),
    ])
    .spacing(step::GAP_XS)
    .into();
    let mut tree = Tree::new(element.as_widget());
    let width = 160.0;
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, 800.0)),
    );
    let row = Layout::new(&node).bounds();
    let said = Layout::new(&node)
        .children()
        .nth(1)
        .expect("the refusal's slot")
        .bounds();
    let shaped = text_paragraph(&tree)
        .expect("the refusal's text")
        .min_bounds();
    assert!(
        row.height <= super::MESSAGE_ACTION_HEIGHT,
        "the refusal fits the action row: {row:?}, text {shaped:?}"
    );
    assert!(
        row.width <= width + 0.1 && said.x + said.width <= width + 0.1,
        "the refusal stays inside the pane: {row:?}, slot {said:?}"
    );
    assert!(
        shaped.width > said.width,
        "the refusal is longer than its slot, so it fades there: slot {said:?}, text {shaped:?}"
    );
}

/// In a narrow block, a long refusal gives way to the block's Copy, which
/// stays whole to try again, and to its caption.
#[test]
fn a_blocks_copy_refusal_leaves_its_copy_and_caption_room() {
    use iced::advanced::{Layout, layout, mouse, widget::Tree};
    let (runtime, _handle) = frame_cost::live_runtime(&[]);
    let refusal = super::text_copy::CopyState::Refused(chat::TEXT_COPY_UNAVAILABLE.into());
    let renderer = crate::app::tests::headless_renderer();
    let mut element = step::code_frame(
        design::caption("output").into(),
        Some("Output".into()),
        Some(Action::DismissComposerNote(runtime.target)),
        refusal,
    );
    let mut tree = Tree::new(element.as_widget());
    let width = 200.0;
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, 800.0)),
    );
    let accessible =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    let copy = button_bounds(&accessible, "Copy again").expect("the block keeps its Copy");
    assert!(
        copy.x1 - copy.x0 >= 16.0 && copy.x1 <= f64::from(width) + 0.1,
        "the Copy keeps its size inside the block: {copy:?}"
    );
    let header = Layout::new(&node).bounds();
    assert!(header.width <= width + 0.1, "{header:?}");
}

#[test]
fn saved_history_composer_offers_attachment_in_its_actions_without_enabling_send() {
    use iced::advanced::{
        Layout, Shell, clipboard, layout, mouse,
        widget::{Operation, Tree, operation::Focusable},
    };
    struct Bounds {
        id: widget::Id,
        rect: Option<iced::Rectangle>,
    }
    impl Operation for Bounds {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: iced::Rectangle,
            _: &mut dyn Focusable,
        ) {
            if id == Some(&self.id) {
                self.rect = Some(bounds);
            }
        }
    }
    let renderer = crate::app::tests::headless_renderer();
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    for transitioning in [false, true] {
        let (mut runtime, _) = frame_cost::live_runtime(&[]);
        runtime.session.launch.session_id = Some("12345678-1234-4234-8234-123456789abc".into());
        runtime.session.native_continuity = chat::NativeContinuity::ReconnectOnly;
        runtime.session.proof = Some(crate::model::HostSessionProof {
            host_session_id: "fixture-host".into(),
            boot_id: "fixture-boot".into(),
            host_incarnation: "fixture-incarnation".into(),
        });
        let snapshot = Snapshot {
            session_id: runtime.session.launch.session_id.clone(),
            exited: true,
            read_only_reason: Some("Working directory no longer exists".into()),
            ..Default::default()
        };
        runtime.connection = Connection::Live(Arc::new(ClientHandle::fixture(
            runtime.session.clone(),
            snapshot.clone(),
        )));
        runtime.snapshot = Arc::new(snapshot);
        assert!(runtime.has_connected_saved_history(&runtime.snapshot));
        assert!(!runtime.snapshot.capabilities.attachments);
        let target = runtime.target;
        // Attaching is one of the `+` menu's choices, and opening the
        // menu starts keyboard focus on it.
        runtime.composer_actions = true;
        assert_eq!(
            runtime.composer_action_rows(transitioning, false),
            [(ComposerRow::Attach, !transitioning)]
        );
        let mut element = runtime.view(
            None,
            transitioning,
            true,
            &shortcuts,
            600.0,
            0.0,
            Place::default(),
            true,
            None,
            vec![],
            true,
        );
        let mut tree = Tree::new(element.as_widget());
        let viewport = iced::Rectangle::with_size(iced::Size::new(600.0, 800.0));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, viewport.size()),
        );
        let mut overlay = element
            .as_widget_mut()
            .overlay(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &viewport,
                iced::Vector::ZERO,
            )
            .expect("the open actions menu draws over the transcript");
        let menu = overlay.as_overlay_mut().layout(&renderer, viewport.size());
        let mut bounds = Bounds {
            id: card_control_id(target.card, "chat-attach"),
            rect: None,
        };
        overlay
            .as_overlay_mut()
            .operate(Layout::new(&menu), &renderer, &mut bounds);
        let rect = bounds
            .rect
            .expect("the actions menu offers its attachment control");
        assert!(rect.width > 0.0 && rect.height > 0.0 && rect.y < viewport.height);
        let cursor = mouse::Cursor::Available(iced::Point::new(rect.center_x(), rect.center_y()));
        let mut messages = vec![];
        for event in [
            mouse::Event::ButtonPressed(mouse::Button::Left),
            mouse::Event::ButtonReleased(mouse::Button::Left),
        ] {
            let mut shell = Shell::new(&mut messages);
            overlay.as_overlay_mut().update(
                &iced::Event::Mouse(event),
                Layout::new(&menu),
                cursor,
                &renderer,
                &mut clipboard::Null,
                &mut shell,
            );
        }
        // A press anywhere in the menu reports that the keyboard left its
        // search, which changes nothing else.
        messages.retain(|message| {
            !matches!(message,
                Message::ChatUi(Action::ComposerSearchFocus(left, false)) if *left == target)
        });
        if transitioning {
            assert!(messages.is_empty(), "switching disables draft controls");
        } else {
            // The press admits exactly one chooser, without editing or
            // submitting the draft beneath the menu.
            assert!(
                matches!(messages.as_slice(), [
                    Message::ChatUi(Action::Attach(found)),
                ] if *found == target),
                "attachment control emitted unexpected messages: {messages:?}; bounds={rect:?}"
            );
        }
    }
}

#[test]
fn review_artifact_button_retains_exact_uri_and_rendered_origin_without_answering() {
    use iced::advanced::{Layout, layout, mouse, widget::Tree};
    use iced::{Point, Rectangle, Size};
    for (question, button_label, expected_uri) in [
        (
            "Compare tree-real-*.png and [Expanded](docs/tree%20expanded.png).",
            "Open artifact: Expanded",
            "docs/tree%20expanded.png",
        ),
        (
            "Compare tree-real-*.png and [Manifest](Cargo.toml:42).",
            "Open artifact: Manifest",
            "Cargo.toml:42",
        ),
        (
            "Compare tree-real-*.png and [Source](main.rs:42:7).",
            "Open artifact: Source",
            "main.rs:42:7",
        ),
        (
            "Compare tree-real-*.png and [Unicode source](src/résumé.rs:9:2).",
            "Open artifact: Unicode source",
            "src/résumé.rs:9:2",
        ),
        (
            "Compare tree-real-*.png and [Source revision](file:///producing/worktree/main.rs?revision=7:3#L12:3).",
            "Open artifact: Source revision",
            "file:///producing/worktree/main.rs?revision=7:3#L12:3",
        ),
        (
            "Compare tree-real-*.png and [Filtered source](FILE:/producing/worktree/main.rs?filter=*?[one]{a,b}#section[one]).",
            "Open artifact: Filtered source",
            "FILE:/producing/worktree/main.rs?filter=*?[one]{a,b}#section[one]",
        ),
        (
            "Compare tree-real-*.png and [Literal source](file:///producing/worktree/literal%2A%3F%5Bone%5D.rs?revision=7:3#L12:3).",
            "Open artifact: Literal source",
            "file:///producing/worktree/literal%2A%3F%5Bone%5D.rs?revision=7:3#L12:3",
        ),
        (
            // Only the drawn label gives way, fading; its name says all of
            // it, and the URI is unchanged.
            "Compare tree-real-*.png and [Screenshot of the expanded tree after the collapsed rows were restored from the saved layout file](docs/tree.png).",
            "Open artifact: Screenshot of the expanded tree after the collapsed rows were restored from the saved layout file",
            "docs/tree.png",
        ),
    ] {
        let request = chat::Request {
            kind: chat::RequestKind::Question,
            id: "review".into(),
            title: "Review".into(),
            description: String::new(),
            fields: vec![chat::Field {
                id: question.into(),
                label: question.into(),
                description: "Screenshots".into(),
                choices: vec![],
                multiple: false,
                secret: false,
                initial: String::new(),
                choices_only: false,
            }],
            actions: vec![],
            subject: None,
        };
        let answers = Answers::new();
        let target = Target {
            card: CardId::new(),
            generation: 17,
        };
        let document = Some(PathBuf::from("/producing/worktree/.chat"));
        let answer_context = AnswerContext::fixture(TerminalId::new());
        let mut element = RequestCard::new(target, answer_context.clone(), &request, &answers)
            .view()
            .map(move |message| capture_document_link(message, target, &document));
        let renderer = crate::app::tests::headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let viewport = Rectangle::with_size(Size::new(520.0, 1000.0));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let accessible =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let buttons: Vec<_> = a11y_nodes(&accessible)
            .filter(|node| {
                node.node().role() == iced_accessibility::accesskit::Role::Button
                    && node
                        .node()
                        .label()
                        .is_some_and(|label| label.starts_with("Open artifact:"))
            })
            .collect();
        assert_eq!(
            buttons.len(),
            1,
            "the bare pattern never becomes a file action"
        );
        assert_eq!(buttons[0].node().label(), Some(button_label));
        let bounds = buttons[0].node().bounds().unwrap();
        let cursor = mouse::Cursor::Available(Point::new(
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        ));
        let mut messages = Vec::new();
        click(
            &mut element,
            &mut tree,
            Layout::new(&node),
            &renderer,
            cursor,
            &viewport,
            &mut messages,
        );
        assert!(
            matches!(messages.as_slice(), [Message::ChatUi(Action::OpenDocumentFrom(found, Some(origin), uri))]
            if *found == target && origin == Path::new("/producing/worktree/.chat") && uri == expected_uri)
        );
        assert_eq!(
            request.fields[0].id, question,
            "the provider answer key stays literal"
        );
        assert!(
            answers.is_empty(),
            "opening an artifact must not answer the question"
        );
    }
}

#[test]
fn recorded_message_timestamp_reads_relative_to_now_and_says_when_it_changes() {
    let calendar = |now: &str| {
        crate::ui_controls::Calendar::new(now.parse().unwrap(), jiff::tz::TimeZone::UTC)
    };
    // 2026-12-09T14:00:00Z.
    let at = 1_796_824_800_000;
    let ((stamped, label, full), changes) =
        recorded_message_stamp(at, &calendar("2026-12-09T14:05:30Z")).unwrap();
    assert_eq!(stamped, at);
    assert_eq!(label, "5 min ago");
    assert_eq!(full, "Wednesday, December 9, 2026 at 14:00");
    assert_eq!(changes, Some("2026-12-09T14:06:00Z".parse().unwrap()));
    let ((_, label, _), _) = recorded_message_stamp(at, &calendar("2026-12-10T09:00:00Z")).unwrap();
    assert_eq!(label, "Yesterday at 14:00");
}

#[test]
fn a_question_offers_a_box_to_type_in_only_where_the_agent_takes_typed_text() {
    use iced::advanced::widget::{Operation, operation::TextInput};
    use iced::advanced::{Layout, mouse};
    #[derive(Default)]
    struct Inputs(Vec<Option<widget::Id>>);
    impl Operation for Inputs {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn text_input(
            &mut self,
            id: Option<&widget::Id>,
            _: iced::Rectangle,
            _: &mut dyn TextInput,
        ) {
            self.0.push(id.cloned());
        }
    }
    let choice = |id: &str| chat::Choice {
        id: id.into(),
        label: id.into(),
        description: String::new(),
    };
    let field = |id: &str, choices: Vec<chat::Choice>, choices_only: bool| chat::Field {
        id: id.into(),
        label: id.into(),
        description: String::new(),
        choices,
        multiple: false,
        secret: false,
        initial: String::new(),
        choices_only,
    };
    let question = "Which color should I use?";
    let answers = Answers::new();
    let target = Target {
        card: CardId::new(),
        generation: 1,
    };
    let answer_context = AnswerContext::fixture(TerminalId::new());
    let renderer = crate::app::tests::headless_renderer();
    for waiting in [
        chat::CLAUDE_QUESTION_WAITING,
        chat::CLAUDE_SINGLE_QUESTION_WAITING,
    ] {
        let request = chat::Request {
            kind: chat::RequestKind::Question,
            id: "ask".into(),
            title: "Questions".into(),
            description: waiting.into(),
            fields: vec![
                field("closed", vec![choice("warm"), choice("dry")], true),
                chat::Field {
                    label: "Color".into(),
                    description: question.into(),
                    ..field(question, vec![choice("green"), choice("red")], false)
                },
                // A field with nothing to choose takes text whatever it says.
                field("plain", vec![], true),
            ],
            actions: vec![choice("accept")],
            subject: None,
        };
        let mut element =
            RequestCard::new(target, answer_context.clone(), &request, &answers).view();
        let (mut tree, node) = laid_out(&mut element, &renderer, iced::Size::new(520.0, 1000.0));
        let inputs = operated(&mut element, &mut tree, &node, &renderer, Inputs::default());
        let typed_into: Vec<&str> = ["closed", question, "plain"]
            .into_iter()
            .enumerate()
            .filter(|(index, _)| {
                inputs
                    .0
                    .contains(&Some(question_text_id(target, &request, *index)))
            })
            .map(|(_, field)| field)
            .collect();
        assert_eq!(typed_into, [question, "plain"], "{waiting}: {:?}", inputs.0);
        let nodes =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let names: Vec<_> = a11y_nodes(&nodes)
            .filter(|node| node.node().role() == iced_accessibility::accesskit::Role::TextInput)
            .filter_map(|node| node.node().label())
            .collect();
        assert_eq!(names, [question, "plain"], "{waiting}");
    }

    // A refusal can carry a note, whose box waits to be asked for.
    let approval = chat::Request {
        kind: chat::RequestKind::Approval,
        id: "run".into(),
        title: "Claude: Bash".into(),
        description: String::new(),
        fields: vec![field(chat::DENIAL_NOTE, vec![], false)],
        actions: vec![choice("allow"), choice(chat::DENY)],
        subject: None,
    };
    for noting in [false, true] {
        let mut element = RequestCard {
            noting,
            ..RequestCard::new(target, answer_context.clone(), &approval, &answers)
        }
        .view();
        let (mut tree, node) = laid_out(&mut element, &renderer, iced::Size::new(520.0, 1000.0));
        let inputs = operated(&mut element, &mut tree, &node, &renderer, Inputs::default());
        assert_eq!(inputs.0.len(), usize::from(noting), "{:?}", inputs.0);
        let nodes =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let buttons: Vec<_> = a11y_nodes(&nodes)
            .filter(|node| node.node().role() == iced_accessibility::accesskit::Role::Button)
            .filter_map(|node| node.node().label())
            .collect();
        let expected = if noting {
            ["Remove note", "allow", "deny"]
        } else {
            ["allow", "deny", "Deny with a note"]
        };
        assert_eq!(buttons, expected);
    }
}

/// Unchosen answers without a mark read as plain text, and nothing told one
/// answer from several.
#[test]
fn every_answer_carries_a_mark_and_stays_one_control() {
    use iced::advanced::{
        Layout, mouse,
        widget::{Operation, operation::Focusable},
    };
    use iced_accessibility::accesskit::Role;

    /// How many controls Tab stops at.
    #[derive(Default)]
    struct Stops(usize);
    impl Operation for Stops {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            _: Option<&widget::Id>,
            _: iced::Rectangle,
            state: &mut dyn Focusable,
        ) {
            self.0 += usize::from(state.is_focus_stop());
        }
    }

    /// The squares the size of a mark in `layout`.
    fn marks(layout: Layout<'_>) -> usize {
        let size = f32::from(design::ROW_ICON_SIZE);
        if layout.bounds().size() == iced::Size::new(size, size) {
            return 1;
        }
        layout.children().map(marks).sum()
    }

    let answer = |id: &str| chat::Choice {
        id: id.into(),
        label: format!("The {id} one"),
        description: "What it means.".into(),
    };
    let target = Target {
        card: CardId::new(),
        generation: 1,
    };
    let context = AnswerContext::fixture(TerminalId::new());
    let renderer = crate::app::tests::headless_renderer();
    for multiple in [false, true] {
        let request = chat::Request {
            kind: chat::RequestKind::Question,
            id: "ask".into(),
            title: "Questions".into(),
            description: String::new(),
            fields: vec![chat::Field {
                id: "color".into(),
                label: "Color".into(),
                description: String::new(),
                choices: ["green", "red", "blue"].map(answer).to_vec(),
                multiple,
                secret: false,
                initial: String::new(),
                choices_only: true,
            }],
            actions: vec![],
            subject: None,
        };
        for chosen in [None, Some("red")] {
            let answers: Answers = chosen
                .map(|id| {
                    let answer = FieldValue {
                        chosen: vec![id.to_owned()],
                        typed: String::new(),
                    };
                    (("ask".to_owned(), "color".to_owned()), answer)
                })
                .into_iter()
                .collect();
            let mut element = field_view(target, &context, &request, 0, &answers, true, true);
            let (mut tree, node) = laid_out(&mut element, &renderer, iced::Size::new(520.0, 600.0));
            let case = format!("several: {multiple}, chosen: {chosen:?}");
            assert_eq!(marks(Layout::new(&node)), 3, "{case}");

            let stops = operated(&mut element, &mut tree, &node, &renderer, Stops::default());
            assert_eq!(stops.0, 3, "{case}");

            let heard = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                mouse::Cursor::Unavailable,
            );
            let controls: Vec<_> = a11y_nodes(&heard)
                .map(|node| node.node().role())
                .filter(|role| matches!(role, Role::Button | Role::CheckBox | Role::RadioButton))
                .collect();
            let row = if multiple {
                Role::Button
            } else {
                Role::RadioButton
            };
            assert_eq!(controls, [row; 3], "{case}");
        }
    }
}

#[test]
fn pending_request_title_is_live() {
    use iced::Size;
    use iced::advanced::{Layout, mouse};

    let request = chat::Request {
        kind: chat::RequestKind::Approval,
        id: "approval".into(),
        title: "Run the command?".into(),
        description: "The agent needs permission to continue.".into(),
        fields: vec![],
        actions: vec![],
        subject: None,
    };
    let answers = Answers::new();
    let target = Target {
        card: CardId::new(),
        generation: 1,
    };
    let renderer = crate::app::tests::headless_renderer();
    let answer_context = AnswerContext::fixture(TerminalId::new());
    for surface in [
        RequestSurface::Transcript,
        RequestSurface::TranscriptOverSubagent,
    ] {
        let mut view = RequestCard {
            available: false,
            surface,
            ..RequestCard::new(target, answer_context.clone(), &request, &answers)
        }
        .view();
        let (tree, layout) = laid_out(&mut view, &renderer, Size::new(520.0, 1000.0));
        let nodes =
            view.as_widget()
                .a11y_nodes(Layout::new(&layout), &tree, mouse::Cursor::Unavailable);
        let title = a11y_nodes(&nodes)
            .find(|node| node.node().label() == Some(request.title.as_str()))
            .expect("the request title is exposed");
        assert_eq!(title.node().live(), Some(Live::Polite));
    }
}

#[test]
fn recorded_timestamp_changes_refresh_retained_footer_without_heartbeat_churn() {
    use iced::advanced::{layout, widget::Tree};
    // Days back, on a minute, so a changed minute changes the label itself.
    let at = (chat::now_ms().unwrap() - 3 * 86_400_000) / 60_000 * 60_000;
    let item = chat::Item {
        id: "dated-retained-answer".into(),
        role: chat::Role::Assistant,
        at: Some(at),
        started_at: Some(at - 120_000),
        content: ItemContent::Text {
            text: "Finished answer".into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
    };
    let (mut runtime, handle) = frame_cost::live_runtime(&[item]);
    let copy = runtime.row_target(&runtime.snapshot.items[0]);
    let mut before = runtime.turn_fingerprint(&runtime.turns[0], false);
    let revision = runtime.cache["dated-retained-answer"].revision;
    let renderer = crate::app::tests::headless_renderer();
    let mut tree = Tree::new(runtime.find_turn_view_for_test().as_widget());
    let inspect = |runtime: &Runtime, tree: &mut Tree| {
        let mut element = runtime.find_turn_view_for_test();
        tree.diff(element.as_widget_mut());
        let node = element.as_widget_mut().layout(
            tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, 1000.0)),
        );
        let texts = operated(&mut element, tree, &node, &renderer, Texts::default());
        texts.0
    };
    let initial = runtime.cache["dated-retained-answer"]
        .stamp
        .as_ref()
        .unwrap()
        .1
        .clone();
    assert!(inspect(&runtime, &mut tree).contains(&initial));
    let mut previous_label = Some(initial);
    for (recorded, changes_label) in [
        (Some(at + 1), false),
        (Some(at + 60_000), true),
        (None, true),
    ] {
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.generation += 1;
        Arc::make_mut(&mut snapshot.items[0]).at = recorded;
        handle.publish_delta_snapshot_for_test(snapshot);
        runtime.refresh();
        preparation::drain_fixture(&mut runtime);
        assert!(Arc::ptr_eq(
            runtime.action_item(&copy).expect("retained Copy owner"),
            &runtime.snapshot.items[0],
        ));
        assert_eq!(
            runtime.inline_copy_text(&copy, CopyPart::Text).as_deref(),
            Some("Finished answer"),
        );
        assert_eq!(
            runtime.cache["dated-retained-answer"].revision, revision,
            "unchanged message body keeps prepared cache"
        );
        let after = runtime.turn_fingerprint(&runtime.turns[0], false);
        assert_eq!(
            after != before,
            changes_label,
            "retained footer tracks its visible time, not subminute observations"
        );
        before = after;
        let texts = inspect(&runtime, &mut tree);
        let label = runtime.cache["dated-retained-answer"]
            .stamp
            .as_ref()
            .map(|stamp| stamp.1.clone());
        if let Some(label) = &label {
            assert!(
                texts.contains(label),
                "same retained Tree draws current recorded label"
            );
        }
        if let Some(previous) = &previous_label
            && label.as_ref() != Some(previous)
        {
            assert!(
                !texts.contains(previous),
                "same retained Tree withdraws obsolete recorded time"
            );
        }
        previous_label = label;
    }
}

#[test]
fn recorded_timestamps_reach_parent_child_and_rebuilt_message_copy_footers() {
    use iced::advanced::{Layout, layout};
    // Three days back, on a minute, so each recorded minute reads as its own
    // label ("Saturday at 14:05"); a time in another year reads by date alone.
    let at = (chat::now_ms().unwrap() - 3 * 86_400_000) / 60_000 * 60_000;
    let parent = chat::Item {
        id: "dated-prompt".into(),
        role: chat::Role::User,
        at: Some(at),
        started_at: Some(at - 120_000),
        content: ItemContent::Text {
            text: "Recorded prompt".into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
    };
    let (mut runtime, handle) = frame_cost::live_runtime(std::slice::from_ref(&parent));
    let child = chat::Item {
        // Opaque message IDs can collide across transcripts.
        id: parent.id.clone(),
        role: chat::Role::Assistant,
        at: Some(at + 120_000),
        content: ItemContent::Text {
            text: "Recorded child answer".into(),
            thinking: true,
            phase: chat::Phase::Commentary,
        },
        ..parent.clone()
    };
    let mut snapshot = (*handle.snapshot()).clone();
    // Publish the permission metadata already accepted by this Runtime;
    // otherwise its no-thread draft fallback must clone each fresh Arc.
    snapshot.permission_mode = runtime.snapshot.permission_mode.clone();
    snapshot.generation += 1;
    let child_id = native_child_fixture().id;
    snapshot.subagents.push(chat::Subagent {
        items: vec![Arc::new(child.clone())],
        ..native_child_fixture()
    });
    handle.publish_delta_snapshot_for_test(snapshot);
    runtime.refresh();
    preparation::drain_fixture(&mut runtime);
    let renderer = crate::app::tests::headless_renderer();
    let target = runtime.target;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    for (selected, item) in [(None, &parent), (Some(child_id), &child)] {
        let child_selected = selected.is_some();
        let before_selection = app.chat_runtime_mut(target).unwrap().snapshot.clone();
        drop(app.handle_chat_ui(Action::SelectSubagent(target, selected)));
        let runtime = app.chat_runtime_mut(target).unwrap();
        preparation::drain_fixture(runtime);
        assert!(Arc::ptr_eq(&before_selection, &runtime.snapshot));
        assert_eq!(runtime.cache[&parent.id].stamp.as_ref().unwrap().0, at);
        let expected = runtime.presentation_cache()[&item.id]
            .stamp
            .clone()
            .expect("parent and child retain recorded time");
        assert_eq!(expected.0, item.at.unwrap());
        let before = runtime.snapshot.clone();
        // Actual disclosure actions rebuild the cache without any new
        // provider publication. The recorded label stays available.
        drop(app.handle_chat_ui(Action::Toggle(target, item.id.clone().into())));
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert!(Arc::ptr_eq(&before, &runtime.snapshot));
        assert_eq!(
            runtime.presentation_cache()[&item.id].stamp.as_ref(),
            Some(&expected)
        );
        let mut footer = runtime.message_copy(item);
        let (mut tree, node) = laid_out(&mut footer, &renderer, iced::Size::new(600.0, 100.0));
        let texts = operated(
            &mut footer,
            &mut tree,
            &node,
            &renderer,
            PlacedTexts::default(),
        );
        let (_, stamp_bounds) = texts
            .0
            .iter()
            .find(|(text, _)| text == &expected.1)
            .expect("real footer contains recorded label");
        let accessible = footer.as_widget().a11y_nodes(
            Layout::new(&node),
            &tree,
            iced::mouse::Cursor::Unavailable,
        );
        let copy = a11y_nodes(&accessible)
            .find(|node| {
                node.node().role() == iced_accessibility::accesskit::Role::Button
                    && node.node().label() == Some("Copy this message")
            })
            .expect("actual Copy action remains accessible");
        let bounds = copy.node().bounds().unwrap();
        assert!(
            stamp_bounds.x + stamp_bounds.width <= bounds.x0 as f32,
            "Copy follows the time in the same footer"
        );
        let cursor = centre(bounds);
        let viewport = iced::Rectangle::with_size(iced::Size::new(600.0, 100.0));
        let mut messages = Vec::new();
        click(
            &mut footer,
            &mut tree,
            Layout::new(&node),
            &renderer,
            iced::mouse::Cursor::Available(cursor),
            &viewport,
            &mut messages,
        );
        assert_eq!(messages.len(), 1);
        assert!(match &messages[0] {
            Message::ChatUi(Action::Copy(target, row, CopyPart::Text)) =>
                *target == runtime.target && row.id == item.id,
            Message::ChatUi(Action::CopyMessage(target, row, _)) =>
                *target == runtime.target && row.id == item.id,
            _ => false,
        });
        drop(footer);
        if child_selected {
            let revision = app.chat_runtime_mut(target).unwrap().child_cache[&item.id].revision;
            let mut previous_label = expected.1;
            for recorded in [Some(at + 180_000), None] {
                let mut snapshot = (*handle.snapshot()).clone();
                snapshot.generation += 1;
                Arc::make_mut(&mut snapshot.subagents[0].items[0]).at = recorded;
                handle.publish_delta_snapshot_for_test(snapshot);
                let runtime = app.chat_runtime_mut(target).unwrap();
                runtime.refresh();
                preparation::drain_fixture(runtime);
                assert_eq!(
                    runtime.child_cache[&item.id].revision, revision,
                    "clock-only publication retains prepared child body"
                );
                assert_eq!(
                    runtime.cache[&parent.id].stamp.as_ref().unwrap().0,
                    at,
                    "same child ID cannot replace the parent timestamp"
                );
                let current = &runtime.snapshot.subagents[0].items[0];
                let label = runtime.child_cache[&item.id]
                    .stamp
                    .as_ref()
                    .map(|stamp| stamp.1.clone());
                let mut footer = runtime.message_copy(current);
                tree.diff(footer.as_widget_mut());
                let node = footer.as_widget_mut().layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, 100.0)),
                );
                let texts = operated(
                    &mut footer,
                    &mut tree,
                    &node,
                    &renderer,
                    PlacedTexts::default(),
                );
                if let Some(label) = &label {
                    assert!(
                        texts.0.iter().any(|(text, _)| text == label),
                        "same native footer Tree draws the changed child timestamp"
                    );
                }
                assert!(
                    !texts.0.iter().any(|(text, _)| text == &previous_label),
                    "same native footer Tree withdraws the obsolete timestamp"
                );
                previous_label = label.unwrap_or_default();
            }
        }
    }
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    Arc::make_mut(&mut snapshot.items[0]).at = None;
    Arc::make_mut(&mut snapshot.subagents[0].items[0]).at = None;
    handle.publish_delta_snapshot_for_test(snapshot);
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.refresh();
    assert!(runtime.cache[&parent.id].stamp.is_none());
    assert!(
        runtime.child_cache[&child.id].stamp.is_none(),
        "missing recorded time never falls back to the current clock"
    );
}

#[test]
fn recorded_selected_child_actions_preserve_disclosure_of_colliding_parent() {
    let parent = chat::Item {
        id: "shared-thought".into(),
        role: chat::Role::Assistant,
        at: Some(1_700_000_000_000),
        started_at: Some(1_700_000_000_000),
        content: ItemContent::Text {
            text: "Parent preview\nDistinct parent reasoning".into(),
            thinking: true,
            phase: chat::Phase::Commentary,
        },
    };
    let child = chat::Item {
        content: ItemContent::Text {
            text: "Child preview\nDistinct child reasoning".into(),
            thinking: true,
            phase: chat::Phase::Commentary,
        },
        ..parent.clone()
    };
    let (mut runtime, handle) = frame_cost::live_runtime(&[parent]);
    let mut snapshot = (*handle.snapshot()).clone();
    // Publish the permission metadata already accepted by this Runtime;
    // otherwise its no-thread draft fallback must clone each fresh Arc.
    snapshot.permission_mode = runtime.snapshot.permission_mode.clone();
    snapshot.generation += 1;
    snapshot.subagents.push(chat::Subagent {
        status: chat::ToolStatus::Succeeded,
        items: vec![Arc::new(child)],
        ..native_child_fixture()
    });
    handle.publish_delta_snapshot_for_test(snapshot);
    runtime.refresh();
    preparation::drain_fixture(&mut runtime);
    let target = runtime.target;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    let renderer = crate::app::tests::headless_renderer();
    let inspect = |runtime: &Runtime| {
        let item = runtime.active_item("shared-thought").unwrap();
        let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
        let mut element = runtime.text_view(
            0,
            item,
            &runtime.presentation_cache()[&item.id],
            turn::Slot::Thinking,
            settings,
        );
        let (mut tree, node) = laid_out(&mut element, &renderer, iced::Size::new(600.0, 1000.0));
        let texts = operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            TextsAndProse::default(),
        );
        texts.0.join(" ")
    };
    assert!(!inspect(app.chat_runtime_mut(target).unwrap()).contains("Distinct parent reasoning"));
    drop(find_navigation::find_for_test(
        &mut app,
        target,
        "Distinct parent reasoning".into(),
    ));
    assert!(inspect(app.chat_runtime_mut(target).unwrap()).contains("Distinct parent reasoning"));
    drop(app.handle_chat_ui(Action::SelectSubagent(target, Some("native-child".into()))));
    preparation::drain_fixture(app.chat_runtime_mut(target).unwrap());
    drop(app.handle_chat_ui(Action::Toggle(target, "shared-thought".into())));
    drop(app.handle_chat_ui(Action::Unfold(
        target,
        "shared-thought".into(),
        "output".into(),
    )));
    assert!(inspect(app.chat_runtime_mut(target).unwrap()).contains("Distinct child reasoning"));
    drop(app.handle_chat_ui(Action::SelectSubagent(target, None)));
    preparation::drain_fixture(app.chat_runtime_mut(target).unwrap());
    drop(app.handle_chat_ui(Action::CloseFind(target)));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert!(!runtime.item_expanded("shared-thought"));
    assert!(!runtime.part_unfolded("shared-thought#output"));
    assert!(!inspect(runtime).contains("Distinct parent reasoning"));
    drop(app.handle_chat_ui(Action::Toggle(target, "shared-thought".into())));
    drop(app.handle_chat_ui(Action::Unfold(
        target,
        "shared-thought".into(),
        "output".into(),
    )));
    assert!(inspect(app.chat_runtime_mut(target).unwrap()).contains("Distinct parent reasoning"));
    drop(app.handle_chat_ui(Action::SelectSubagent(target, Some("native-child".into()))));
    preparation::drain_fixture(app.chat_runtime_mut(target).unwrap());
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert!(runtime.item_expanded("shared-thought"));
    assert!(runtime.part_unfolded("shared-thought#output"));
    assert!(inspect(runtime).contains("Distinct child reasoning"));
    drop(app.handle_chat_ui(Action::Toggle(target, "shared-thought".into())));
    drop(app.handle_chat_ui(Action::Unfold(
        target,
        "shared-thought".into(),
        "output".into(),
    )));
    drop(app.handle_chat_ui(Action::SelectSubagent(target, None)));
    preparation::drain_fixture(app.chat_runtime_mut(target).unwrap());
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert!(runtime.item_expanded("shared-thought"));
    assert!(runtime.part_unfolded("shared-thought#output"));
    assert!(inspect(runtime).contains("Distinct parent reasoning"));
}

/// Notices and more of the same words leave the agent's message its last;
/// work and messages to the agent don't.
#[test]
fn a_conversation_goes_on_after_a_message_with_work_or_words_to_the_agent() {
    let text = |id: &str, role, thinking| {
        Arc::new(chat::Item {
            id: id.into(),
            role,
            at: None,
            started_at: None,
            content: ItemContent::Text {
                text: id.into(),
                thinking,
                phase: chat::Phase::Final,
            },
        })
    };
    let mut snapshot = Snapshot {
        items: vec![
            text("prompt", chat::Role::User, false),
            text("answer", chat::Role::Assistant, false),
            text("rest of it", chat::Role::Assistant, false),
            text("notice", chat::Role::System, false),
        ],
        ..Snapshot::default()
    };
    assert_eq!(went_on_since(&snapshot, "elsewhere"), None);
    assert_eq!(went_on_since(&snapshot, "answer"), Some(false));
    for next in [
        text("thought", chat::Role::Assistant, true),
        text("reply", chat::Role::User, false),
    ] {
        snapshot.items.push(next);
        assert_eq!(went_on_since(&snapshot, "answer"), Some(true));
        snapshot.items.pop();
    }
    // Of what followed, only what came after they last saw it is new.
    let seen = |last: &str| scroll::Seen {
        last: last.into(),
        token: ChangeToken::of(&text(last, chat::Role::Assistant, false).content),
        later: 0,
    };
    assert!(arrived_since(&snapshot, &seen("answer")));
    assert!(!arrived_since(&snapshot, &seen("rest of it")));
    assert!(arrived_since(&snapshot, &seen("elsewhere")));
    // It was arriving when they left, and has more to it now.
    let begun = scroll::Seen {
        token: seen("rest").token,
        ..seen("rest of it")
    };
    assert!(arrived_since(&snapshot, &begun));
    // The window was held for them, and stays behind what arrives.
    snapshot.has_later = true;
    assert!(arrived_since(&snapshot, &seen("notice")));
}

/// What was missed reaches a chat shown again only once the read made for
/// showing it is answered. That takes a reader who rested along; what comes
/// after an answer that nothing was missed comes while they read.
#[test]
fn a_chat_shown_again_catches_up_with_what_it_missed() {
    for missed in [true, false] {
        let long = "One line of a long answer.\n\n".repeat(80);
        let mut reader = NativeReader::new(&[
            said("prompt", chat::Role::User, "Why?"),
            said("answer", chat::Role::Assistant, long),
        ]);
        reader.drain();
        drop(reader.fresh_frame());
        reader.lay_out();
        let rest = reader.runtime().scroll_memory.resting();
        assert_eq!(rest.expect("rests at its first line").message, "answer");

        reader.runtime_mut().set_visible(false).unwrap();
        reader.runtime_mut().set_visible(true).unwrap();
        reader.runtime_mut().refresh();
        assert!(reader.handle.is_behind());
        if !missed {
            reader.handle.deliver_unchanged_for_test();
            reader.runtime_mut().refresh();
        }
        let mut next = (*reader.handle.snapshot()).clone();
        next.generation += 1;
        next.items
            .push(Arc::new(said("reply", chat::Role::User, "And then?")));
        reader.handle.deliver_snapshot_for_test(next);
        reader.runtime_mut().refresh();
        assert_eq!(reader.runtime().scroll_memory.catching_up(), missed);
    }
}

/// What a chat holds when it is shown isn't always what its reader saw last.
/// One attached out of sight they have not seen at all, and one they left at
/// its end may have read ahead to a long answer. Either rests at that answer,
/// and goes on from there to what it missed.
#[test]
fn a_chat_that_holds_what_nobody_saw_yet_catches_up_too() {
    for (attached, missed) in [(true, true), (true, false), (false, true), (false, false)] {
        let mut reader = NativeReader::new(&[said("prompt", chat::Role::User, "Why?")]);
        reader.drain();
        drop(reader.fresh_frame());
        reader.lay_out();
        reader.runtime_mut().set_visible(false).unwrap();
        if attached {
            reader.runtime().scroll_memory.clear();
        }
        let long = "One line of a long answer.\n\n".repeat(80);
        let mut next = (*reader.handle.snapshot()).clone();
        next.generation += 1;
        next.items
            .push(Arc::new(said("answer", chat::Role::Assistant, long)));
        reader.handle.deliver_snapshot_for_test(next.clone());

        reader.runtime_mut().set_visible(true).unwrap();
        reader.drain();
        drop(reader.fresh_frame());
        reader.lay_out();
        let rest = reader.runtime().scroll_memory.resting();
        assert_eq!(rest.expect("rests at its first line").message, "answer");
        if !missed {
            reader.handle.deliver_unchanged_for_test();
            reader.runtime_mut().refresh();
        }
        next.generation += 1;
        next.items
            .push(Arc::new(said("reply", chat::Role::User, "And then?")));
        reader.handle.deliver_snapshot_for_test(next);
        reader.runtime_mut().refresh();
        assert_eq!(
            reader.runtime().scroll_memory.catching_up(),
            missed,
            "attached out of sight: {attached}"
        );
    }
}

/// The window follows what arrives, and would push out what a reader reads.
/// One left at the first line of an answer takes it over with the first notch
/// from there, whichever way, and further notches cost the model nothing.
#[test]
fn a_reader_left_at_an_answer_says_once_that_they_read_on() {
    let long = "One line of a long answer.\n\n".repeat(80);
    for (y, expected) in [(-40.0, Page::Newer), (40.0, Page::Earlier)] {
        let mut reader = NativeReader::new(&[
            said("before", chat::Role::Assistant, long.clone()),
            said("prompt", chat::Role::User, "Why?"),
            said("answer", chat::Role::Assistant, long.clone()),
        ]);
        reader.drain();
        drop(reader.fresh_frame());
        reader.lay_out();
        let rest = reader.runtime().scroll_memory.resting();
        assert_eq!(rest.expect("rests at its first line").message, "answer");

        let mut frame = reader.frame();
        let over = iced::mouse::Cursor::Available(frame.read().viewport.center());
        let mut notch = || {
            let wheel = iced::mouse::Event::WheelScrolled {
                delta: iced::mouse::ScrollDelta::Pixels { x: 0.0, y },
            };
            let messages = frame.update(iced::Event::Mouse(wheel), over);
            messages
                .into_iter()
                .filter_map(|message| match message {
                    Message::ChatUi(Action::Scrolled(_, None, _, direction)) => direction,
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(notch(), [expected]);
        assert!(notch().is_empty());
    }
}

/// Behind a subagent's transcript the conversation is as much out of sight as
/// behind another chat, until the reader is back at it. A window held where
/// they read is as they left it.
#[test]
fn one_back_from_a_subagent_catches_up_with_what_they_missed() {
    use crate::app::chat_ui::tests::subagent;

    let show = |reader: &mut NativeReader, id: Option<&str>| {
        let runtime = reader.runtime_mut();
        runtime.select_subagent(id.map(str::to_owned));
        // One comes that says nothing new.
        runtime.refresh();
    };
    let shown_again = |reader: &mut NativeReader| {
        reader.runtime_mut().set_visible(false).unwrap();
        reader.runtime_mut().set_visible(true).unwrap();
        reader.handle.deliver_unchanged_for_test();
        reader.runtime_mut().refresh();
    };
    let steps: [(&str, bool, &dyn Fn(&mut NativeReader)); 7] = [
        ("at a subagent", true, &|_| {}),
        ("at one from a held window", false, &|_| {}),
        (
            "at one from a held window, shown again",
            false,
            &shown_again,
        ),
        ("at another", true, &|reader| show(reader, Some("other"))),
        ("at one in a chat shown again", true, &shown_again),
        ("back before it", false, &|reader| show(reader, None)),
        ("back as the subagent is gone", false, &|reader| {
            reader.publish(|snapshot| snapshot.subagents.clear());
        }),
    ];
    for (place, missed, step) in steps {
        let long = "One line of a long answer.\n\n".repeat(80);
        let mut reader = NativeReader::new(&[
            said("prompt", chat::Role::User, "Why?"),
            said("answer", chat::Role::Assistant, long),
        ]);
        reader.publish(|snapshot| {
            snapshot.subagents = ["scout", "other"]
                .map(|id| {
                    let asked = Arc::new(said("asked", chat::Role::User, "Look into it"));
                    subagent(id, chat::ToolStatus::Running, vec![asked])
                })
                .into();
        });
        reader.drain();
        drop(reader.fresh_frame());
        reader.lay_out();
        let rest = reader.runtime().scroll_memory.resting();
        assert_eq!(rest.expect("rests at its first line").message, "answer");

        reader.runtime_mut().window_held = place.contains("held window");
        show(&mut reader, Some("scout"));
        step(&mut reader);
        reader.publish(|snapshot| {
            let reply = said("reply", chat::Role::User, "And then?");
            snapshot.items.push(Arc::new(reply));
        });
        show(&mut reader, None);
        assert_eq!(
            reader.runtime().scroll_memory.catching_up(),
            missed,
            "{place}"
        );
    }
}

/// A reply or prompt shorter than its Copy and time keeps those on one line,
/// as wide as they are drawn alone, rather than wrapping them into the
/// message's own width over the message (#7686).
#[test]
fn a_message_shorter_than_its_actions_keeps_them_on_one_line() {
    use iced::advanced::Layout;
    let at = (chat::now_ms().unwrap() - 3 * 86_400_000) / 60_000 * 60_000;
    let text = |id: &str, role, text: &str| chat::Item {
        id: id.into(),
        role,
        at: Some(at),
        started_at: None,
        content: ItemContent::Text {
            text: text.into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
    };
    let items = [
        text("prompt", chat::Role::User, "ok"),
        text("reply", chat::Role::Assistant, "On it."),
    ];
    let (runtime, _handle) = frame_cost::live_runtime(&items);
    let renderer = crate::app::tests::headless_renderer();
    let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
    let stamp_of = |texts: &PlacedTexts, stamp: &str| {
        texts
            .0
            .iter()
            .find(|(text, _)| text == stamp)
            .map(|(_, bounds)| *bounds)
            .expect("the footer shows the recorded time")
    };
    for (index, item) in items.iter().enumerate() {
        let stamp = runtime.cache[&item.id]
            .stamp
            .as_ref()
            .expect("the recorded time is prepared")
            .1
            .clone();
        let mut alone = runtime.message_copy(item);
        let (mut tree, node) = laid_out(&mut alone, &renderer, iced::Size::new(600.0, 100.0));
        let natural = stamp_of(
            &operated(
                &mut alone,
                &mut tree,
                &node,
                &renderer,
                PlacedTexts::default(),
            ),
            &stamp,
        );
        for width in [360.0, 600.0] {
            let mut element = if item.role == chat::Role::User {
                runtime.prompt_view(item)
            } else {
                runtime.text_view(
                    index,
                    item,
                    &runtime.cache[&item.id],
                    turn::slot_of(item),
                    settings,
                )
            };
            let (mut tree, node) = laid_out(&mut element, &renderer, iced::Size::new(width, 400.0));
            let placed = stamp_of(
                &operated(
                    &mut element,
                    &mut tree,
                    &node,
                    &renderer,
                    PlacedTexts::default(),
                ),
                &stamp,
            );
            assert_eq!(
                placed.size(),
                natural.size(),
                "{}: the time keeps its own line at {width}",
                item.id
            );
            assert!(placed.x >= 0.0 && placed.x + placed.width <= width + 0.1);
            assert_eq!(node.size().width, width, "all of its lines are pointed at");
            let accessible = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                iced::mouse::Cursor::Unavailable,
            );
            let copy = a11y_nodes(&accessible)
                .find(|node| node.node().label() == Some("Copy this message"))
                .and_then(|node| node.node().bounds())
                .expect("Copy is in the footer");
            assert!(
                placed.x + placed.width <= copy.x0 as f32,
                "Copy follows the time"
            );
            assert!(
                (copy.y0 as f32) < placed.y + placed.height && placed.y < copy.y1 as f32,
                "{}: Copy and the time share one line",
                item.id
            );
            let body = operated(
                &mut element,
                &mut tree,
                &node,
                &renderer,
                PlacedProse::default(),
            )
            .0
            .into_iter()
            .chain(
                operated(
                    &mut element,
                    &mut tree,
                    &node,
                    &renderer,
                    PlacedTexts::default(),
                )
                .0
                .into_iter()
                .filter(|(text, _)| text == "ok"),
            )
            .map(|(_, bounds)| bounds)
            .next()
            .expect("the message's text is drawn");
            assert!(
                // Beneath the last line, Copy at the end of the column and
                // all of it in the gap before what follows.
                copy.y0 as f32 >= body.y + body.height
                    && (copy.x1 as f32 + MESSAGE_ACTION_PADDING[1] - width).abs() < 0.1
                    && copy.y1 as f32 + MESSAGE_ACTION_PADDING[0]
                        <= node.size().height + step::GAP_L
                    && placed.x + placed.width <= copy.x0 as f32,
                "{}: the actions stay off the message and what follows it at {width}",
                item.id
            );
        }
    }
}

#[test]
fn recorded_tool_timestamp_reserves_footer_space_at_narrow_and_wide_widths() {
    use iced::advanced::{Layout, Shell, clipboard, layout, widget::Tree};
    let item = chat::Item {
        id: "dated-tool-command".into(),
        role: chat::Role::Assistant,
        at: Some(1_700_000_000_000),
        started_at: None,
        content: ItemContent::Command {
            label: "Run focused tests".into(),
            command: "cargo test --lib recorded_timestamp".into(),
            working_directory: "/project".into(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: Some(1000),
            output: "all tests passed".into(),
        },
    };
    let (mut runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
    runtime.expanded.edit().insert(item.id.clone());
    let stamp = runtime.cache[&item.id]
        .stamp
        .as_ref()
        .expect("recorded command time is prepared")
        .1
        .clone();
    let renderer = crate::app::tests::headless_renderer();
    for width in [160.0, 240.0, 600.0] {
        let mut element = runtime.step_view(
            &item,
            &runtime.cache[&item.id],
            design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT),
        );
        let mut tree = Tree::new(element.as_widget());
        let limits =
            layout::Limits::new(iced::Size::new(width, 0.0), iced::Size::new(width, 1000.0));
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let layout = Layout::new(&node);
        // `step_row` wraps its column in `expanded_row_container`; the header
        // is the first child inside that column.
        let header = layout
            .children()
            .next()
            .unwrap()
            .children()
            .next()
            .unwrap()
            .bounds();
        let mut texts = PlacedTexts::default();
        element
            .as_widget_mut()
            .operate(&mut tree, layout, &renderer, &mut texts);
        let stamp_bounds = texts
            .0
            .iter()
            .find(|(text, _)| text == &stamp)
            .map(|(_, bounds)| bounds)
            .expect("expanded detail retains the recorded time");
        let accessible =
            element
                .as_widget()
                .a11y_nodes(layout, &tree, iced::mouse::Cursor::Unavailable);
        let copy = a11y_nodes(&accessible)
            .find(|node| {
                node.node().role() == iced_accessibility::accesskit::Role::Button
                    && node.node().label() == Some("Copy this message")
            })
            .unwrap()
            .node()
            .bounds()
            .unwrap();
        assert!(
            copy.y0 >= f64::from(header.y + header.height),
            "Copy overlay sits below the header"
        );
        assert!(
            stamp_bounds.y >= header.y + header.height,
            "recorded time does not cover the command or duration"
        );
        assert!(stamp_bounds.x >= 0.0);
        assert!(stamp_bounds.x + stamp_bounds.width <= copy.x0 as f32);
        assert!(copy.x0 >= 0.0 && copy.x1 <= f64::from(width) + 0.1);
        let cursor = centre(copy);
        let viewport = iced::Rectangle::with_size(iced::Size::new(width, 1000.0));
        let mut messages = Vec::new();
        // Clicking where the floating overlay sits BEFORE hovering the expanded
        // body must not activate Copy or steal clicks from the row below.
        element.as_widget_mut().update(
            &mut tree,
            &iced::Event::Mouse(iced::mouse::Event::CursorMoved { position: cursor }),
            layout,
            iced::mouse::Cursor::Available(cursor),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        click(
            &mut element,
            &mut tree,
            layout,
            &renderer,
            iced::mouse::Cursor::Available(cursor),
            &viewport,
            &mut messages,
        );
        assert!(
            messages.is_empty(),
            "hidden under-overlay must not steal clicks before the message is hovered"
        );
        // Hovering the expanded detail body reveals the overlay so clicking
        // Copy in the overlay activates the action without growing row height.
        let body_point = iced::Point::new(
            width * 0.5,
            (header.y + header.height + node.bounds().height) * 0.5,
        );
        element.as_widget_mut().update(
            &mut tree,
            &iced::Event::Mouse(iced::mouse::Event::CursorMoved {
                position: body_point,
            }),
            layout,
            iced::mouse::Cursor::Available(body_point),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        {
            let mut overlay = element
                .as_widget_mut()
                .overlay(&mut tree, layout, &renderer, &viewport, iced::Vector::ZERO)
                .expect("hovering the expanded detail reveals the Copy overlay");
            let overlay_node = overlay.as_overlay_mut().layout(&renderer, viewport.size());
            let overlay_layout = Layout::new(&overlay_node);
            for event in [
                iced::Event::Mouse(iced::mouse::Event::CursorMoved { position: cursor }),
                iced::Event::Mouse(iced::mouse::Event::ButtonPressed(iced::mouse::Button::Left)),
                iced::Event::Mouse(iced::mouse::Event::ButtonReleased(
                    iced::mouse::Button::Left,
                )),
            ] {
                overlay.as_overlay_mut().update(
                    &event,
                    overlay_layout,
                    iced::mouse::Cursor::Available(cursor),
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut messages),
                );
            }
        }
        assert_eq!(messages.len(), 1);
        assert!(match &messages[0] {
            Message::ChatUi(Action::Copy(target, row, CopyPart::Text)) =>
                *target == runtime.target && row.id == item.id,
            Message::ChatUi(Action::CopyMessage(target, row, _)) =>
                *target == runtime.target && row.id == item.id,
            _ => false,
        });
        let after = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert_eq!(
            node.size(),
            after.size(),
            "hover/copy does not change the reserved row height"
        );
    }
}

pub(super) fn native_child_fixture() -> chat::Subagent {
    chat::Subagent {
        id: "native-child".into(),
        kind: "Scout".into(),
        description: "Inspect repository".into(),
        status: chat::ToolStatus::Running,
        model: None,
        waiting: false,
        detail: String::new(),
        background: true,
        items: Vec::new(),
    }
}

#[test]
fn native_cost_estimates_are_labeled_and_say_when_they_may_be_off() {
    let (label, tooltip) = cost_estimate_label(crate::chat::pricing::CostEstimate {
        microusd: 25_000,
        partial: false,
    });
    assert_eq!(label, "$0.03 est.");
    assert!(tooltip.contains("A ChatGPT plan isn't billed by the token"));
    let checked = format!("as of {},", crate::chat::pricing::RATES_CHECKED);
    assert!(tooltip.contains(&checked), "{tooltip}");
    let (label, tooltip) = cost_estimate_label(crate::chat::pricing::CostEstimate {
        microusd: 1_000,
        partial: true,
    });
    assert_eq!(label, "<$0.01 est.");
    assert!(tooltip.contains("the real total may differ"));
}

#[test]
fn fast_mode_explains_preference_and_cooldown_without_protocol_terms() {
    let preference = crate::chat::FastMode {
        state: crate::chat::FastModeState::Off,
        disabled_reason: Some("sdk_opt_in_required".into()),
    };
    assert!(preference.changeable());
    assert_eq!(
        fast_mode_tooltip(&preference),
        "Enable faster responses for subsequent turns. This can use more of your usage limit or cost more."
    );
    assert!(!fast_mode_tooltip(&preference).contains("sdk"));
    let default_off = crate::chat::FastMode {
        state: crate::chat::FastModeState::Off,
        disabled_reason: None,
    };
    assert_eq!(
        fast_mode_tooltip(&default_off),
        "Use the agent's faster mode for subsequent turns. It can use more of your usage limit or cost more."
    );
    let cooldown = crate::chat::FastMode {
        state: crate::chat::FastModeState::Cooldown,
        disabled_reason: None,
    };
    assert!(cooldown.enabled());
    assert!(fast_mode_tooltip(&cooldown).contains("temporarily cooling down"));
}

#[test]
fn assistant_activity_uses_action_footer_as_separation_without_hover_reflow() {
    use iced::advanced::{
        Layout, layout,
        widget::{Operation, Tree},
    };
    struct Probe {
        summary: String,
        bounds: HashMap<String, iced::Rectangle>,
    }
    impl Operation for Probe {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn text(
            &mut self,
            _: Option<&iced::advanced::widget::Id>,
            bounds: iced::Rectangle,
            text: &str,
        ) {
            if text == self.summary {
                self.bounds.insert("activity".into(), bounds);
            }
        }
        fn custom(
            &mut self,
            _: Option<&iced::advanced::widget::Id>,
            bounds: iced::Rectangle,
            state: &mut dyn std::any::Any,
        ) {
            if let Some(state) = state.downcast_ref::<selectable_prose::State>() {
                for key in [
                    "Before activity.",
                    "After activity.",
                    "New user exchange.\nA second line.",
                ] {
                    if state.plain.as_ref() == key {
                        self.bounds.insert(key.into(), bounds);
                    }
                }
            }
        }
    }
    let text = |id: &str, role, text: &str| chat::Item {
        id: id.into(),
        role,
        content: ItemContent::Text {
            text: text.into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
        at: None,
        started_at: None,
    };
    let items = vec![
        text("before", chat::Role::Assistant, "Before activity."),
        chat::Item {
            id: "tool".into(),
            role: chat::Role::Assistant,
            content: ItemContent::Command {
                label: "Check fixture".into(),
                command: "true".into(),
                working_directory: "/project".into(),
                action: chat::CommandAction::Run,
                status: chat::ToolStatus::Succeeded,
                exit_code: Some(0),
                duration_ms: None,
                output: "visible when expanded".into(),
            },
            at: None,
            started_at: None,
        },
        text("after", chat::Role::Assistant, "After activity."),
        text(
            "new-prompt",
            chat::Role::User,
            "New user exchange.\nA second line.",
        ),
    ];
    let renderer = crate::app::tests::headless_renderer();
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    for width in [360.0, 780.0] {
        let (runtime, _handle) = frame_cost::live_runtime(&items);
        let summary = runtime
            .turns
            .iter()
            .find(|turn| !turn.steps.is_empty())
            .unwrap()
            .summary
            .clone();
        let mut element = view_with(&runtime, &shortcuts, width);
        let mut tree = Tree::new(&element);
        let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, 1000.0));
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let probe = operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            Probe {
                summary: summary.clone(),
                bounds: Default::default(),
            },
        );
        let before = probe.bounds["Before activity."];
        let activity = probe.bounds["activity"];
        let after = probe.bounds["After activity."];
        let next_prompt = probe.bounds["New user exchange.\nA second line."];
        let before_gap = activity.y - (before.y + before.height);
        let after_gap = after.y - (activity.y + activity.height);
        let exchange_gap = next_prompt.y - (after.y + after.height);
        assert!(
            (0.0..=40.0).contains(&before_gap),
            "idle activity gap {before_gap} at width {width}"
        );
        assert!(
            (before_gap - after_gap).abs() < 0.1,
            "{before_gap} above activity and {after_gap} below it at width {width}"
        );
        assert!(
            exchange_gap >= before_gap && exchange_gap <= 44.0,
            "new exchange gap {exchange_gap} at width {width}"
        );
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &iced::Event::Mouse(iced::mouse::Event::CursorMoved {
                position: before.center(),
            }),
            Layout::new(&node),
            iced::mouse::Cursor::Available(before.center()),
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut iced::advanced::Shell::new(&mut messages),
            &iced::Rectangle::new(iced::Point::ORIGIN, iced::Size::new(width, 1000.0)),
        );
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let hovered = operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            Probe {
                summary,
                bounds: Default::default(),
            },
        );
        assert_eq!(
            hovered.bounds, probe.bounds,
            "hover controls must not move neighboring messages"
        );
    }
}

#[test]
fn unstarted_conversation_footer_is_a_neutral_draft_not_a_pending_connection() {
    for provider in [Provider::Claude, Provider::Codex, Provider::Omp] {
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let session = chat::Session {
            id: crate::model::TerminalId::new(),
            launch: chat::Launch {
                provider,
                recipe: crate::model::LaunchRecipe::shell(PathBuf::from("/unused")).unwrap(),
                session_id: None,
                draft_model: None,
            },
            proof: None,
            terminal: None,
            owned_codex_listener: None,
            native_continuity: chat::NativeContinuity::ReconnectOnly,
        };
        let mut draft = Runtime::draft(
            target,
            session.clone(),
            Snapshot::default(),
            true,
            crate::settings::SyntaxTheme::default(),
        );
        assert!(draft.is_draft());
        assert!(draft.handle().is_none());
        assert!(draft.queued.is_none());
        assert!(!draft.snapshot.ready);
        assert_eq!(draft.conversation_status(false), (None, "Draft".into()));

        draft
            .composer
            .perform(text_editor::Action::Edit(text_editor::Edit::Paste(
                Arc::new("Unsent local draft".into()),
            )));
        assert_eq!(draft.composer.text(), "Unsent local draft");
        assert!(draft.handle().is_none());
        assert!(draft.queued.is_none());
        assert_eq!(draft.conversation_status(false), (None, "Draft".into()));
        assert_eq!(draft.conversation_status(true).1, "Switching chat");
        draft.error = Some("Local attachment could not be read".into());
        assert_eq!(
            draft.conversation_status(false),
            (Some(Icon::Error), "Error".into())
        );

        let connecting = Runtime::new(
            target,
            session,
            Connection::Connecting,
            true,
            crate::settings::SyntaxTheme::default(),
        );
        assert!(!connecting.is_draft());
        assert!(connecting.handle().is_none());
        assert_eq!(
            connecting.conversation_status(false),
            (Some(Icon::AgentWorking), "Connecting".into())
        );
    }
    let (live, _handle) = frame_cost::live_runtime(&[]);
    assert!(!live.is_draft());
    assert!(live.handle().is_some());
    assert_eq!(live.conversation_status(false), (None, "Ready".into()));
}

/// A turn that ended without its provider saying how reads as that, not as
/// a finish: in the status, in the caption that closes the transcript, and
/// in its own notice rather than an answer's footer, where it would pass as
/// the time of an ordinary finish.
#[test]
fn a_turn_without_an_outcome_reads_as_unknown_not_finished() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.ready = true;
    snapshot.finished_at = Some(42);
    snapshot.detail = chat::TURN_OUTCOME_UNKNOWN.into();
    snapshot.items = vec![
        super::super::tests::item("ask", chat::Role::User, super::super::tests::text("Do it")),
        super::super::tests::presentation_text("answer", "Done, I think."),
    ];
    assert_eq!(
        runtime.conversation_status(false),
        (Some(Icon::Unconfirmed), "Outcome unknown".to_owned())
    );
    assert_eq!(runtime.finished_outcome().label(), "Outcome unknown");
    // The provider's account of the quiet end stands beside it as an error;
    // it says more than "Finished with error" would.
    Arc::make_mut(&mut runtime.snapshot).error =
        Some("Claude went idle without reporting how the message ended.".into());
    assert_eq!(runtime.finished_outcome().label(), "Outcome unknown");
    Arc::make_mut(&mut runtime.snapshot).error = None;

    runtime.finished_stamp = Some(FinishedStamp {
        at: 42,
        when: "5 min ago".into(),
        full: "Thursday, November 5, 2026 at 12:00".into(),
        outcome: TurnOutcome::Unknown,
    });
    assert_eq!(
        runtime.closing_caption().map(|(caption, _)| caption),
        Some("Ended 5 min ago · outcome unknown".into())
    );
    assert!(runtime.unknown_outcome_notice().is_some());
    assert!(
        runtime
            .unknown_outcome_text("5 min ago")
            .starts_with("This turn ended 5 min ago without reporting")
    );
    // An outcome said after the turn came to rest moves an ordinary finish
    // of the same turn, though a later detail of any other kind does not.
    runtime.finished_stamp.as_mut().unwrap().outcome = TurnOutcome::Finished;
    let mut published = (*runtime.snapshot).clone();
    published.generation += 1;
    published.detail = "Codex reported a system error".into();
    runtime.install_snapshot(Arc::new(published.clone()), None);
    assert_eq!(runtime.finished_outcome().label(), "Finished");
    published.generation += 1;
    published.detail = chat::TURN_FAILED.into();
    runtime.install_snapshot(Arc::new(published.clone()), None);
    assert_eq!(runtime.finished_outcome().label(), "Failed");
    runtime.finished_stamp.as_mut().unwrap().outcome = TurnOutcome::Finished;
    published.generation += 1;
    published.detail = chat::TURN_OUTCOME_UNKNOWN.into();
    runtime.install_snapshot(Arc::new(published), None);
    assert_eq!(runtime.finished_outcome().label(), "Outcome unknown");

    // Once stamped, a later detail does not rewrite how the turn ended.
    Arc::make_mut(&mut runtime.snapshot).detail = "Ready".into();
    assert_eq!(runtime.finished_outcome().label(), "Outcome unknown");
    // Any other outcome closes with the settled turn-state row, with no notice.
    runtime.finished_stamp.as_mut().unwrap().outcome = TurnOutcome::Finished;
    assert_eq!(
        runtime.closing_caption().map(|(caption, _)| caption),
        Some("Finished 5 min ago".into())
    );
    assert!(runtime.unknown_outcome_notice().is_none());
    assert_eq!(runtime.closing().map(|(.., again)| again), Some(None));
    // What it left running is said beside that, not instead of it.
    let server = crate::agent::background::Task::new(None, "npm run dev", true);
    Arc::make_mut(&mut runtime.snapshot).left_running =
        crate::agent::background::Tasks::new([server]);
    assert_eq!(
        runtime.closing_caption().map(|(caption, _)| caption),
        Some("Finished 5 min ago".into())
    );
    Arc::make_mut(&mut runtime.snapshot).left_running = Default::default();
    // A chat that runs again by itself says so, and the same reading offers
    // its inline `"runs again at …"` words as a direct control to Scheduled.
    Arc::make_mut(&mut runtime.snapshot).schedule = chat::Schedule {
        jobs: vec![chat::ScheduledJob {
            id: "loop".into(),
            cron: "17,47 * * * *".into(),
            recurring: true,
            next_at: Some(chat::now_ms().unwrap() + 20 * 60_000),
            ..Default::default()
        }],
        kept: true,
        ..Default::default()
    };
    let (caption, full, again) = runtime.closing().unwrap();
    assert_eq!(caption, "Finished 5 min ago");
    let again_text = again.clone().expect("inline runs-again clause");
    assert!(again_text.starts_with("runs again at "), "{again_text}");
    assert_eq!(
        runtime.closing_caption().map(|(caption, _)| caption),
        Some(format!("Finished 5 min ago · {again_text}"))
    );
    // The closing line exposes the `"runs again at …"` control directly in its
    // accessibility tree without requiring pointer hover.
    {
        use super::super::test_support::{a11y_nodes, laid_out};
        use cosmic::iced::{Size, advanced::Layout, mouse};

        let mut row = runtime.settled_turn_row(caption, full, again);
        let renderer = crate::app::tests::headless_renderer();
        let (tree, layout) = laid_out(&mut row, &renderer, Size::new(640.0, 80.0));
        let nodes =
            row.as_widget()
                .a11y_nodes(Layout::new(&layout), &tree, mouse::Cursor::Unavailable);
        let expected_name = format!("{again_text}, show what is scheduled");
        assert!(
            a11y_nodes(&nodes).any(|node| {
                node.node().role() == iced_accessibility::accesskit::Role::Button
                    && node.node().label() == Some(expected_name.as_str())
            }),
            "closing line must expose inline schedule button without hover"
        );
    }
}

/// A chat reopened after its process ended has no finish anyone saw. It says
/// when it was last at work, and nothing of how its turn ended.
#[test]
fn a_reopened_chat_says_when_it_was_last_active() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let now = chat::now_ms().unwrap();
    let last = now - 5 * 60_000 - 5_000;
    let mut ask = super::super::tests::item(
        "ask",
        chat::Role::User,
        super::super::tests::text("Tidy the shed"),
    );
    Arc::make_mut(&mut ask).at = Some(last - 60_000);
    let mut answer = super::super::tests::presentation_text("answer", "It is tidy.");
    Arc::make_mut(&mut answer).at = Some(last);
    let mut published = chat::Snapshot {
        ready: true,
        generation: runtime.snapshot.generation + 1,
        items: vec![ask, answer],
        ..Default::default()
    };
    let install = |runtime: &mut Runtime, published: &mut chat::Snapshot| {
        published.generation += 1;
        runtime.install_snapshot(Arc::new(published.clone()), None);
        runtime.closing_caption().map(|(caption, _)| caption)
    };
    let caption = install(&mut runtime, &mut published).unwrap();
    assert_eq!(caption, "Last active 5 min ago");
    let (_, full) = runtime.closing_caption().unwrap();
    let calendar = crate::ui_controls::Calendar::now();
    assert_eq!(full, FinishedStamp::read(last, &calendar).unwrap().1);
    assert!(runtime.finished_stamp.is_none());
    assert!(runtime.said_ending(None).1.is_none());
    // Read again later, it is as long ago as it then is.
    let later = runtime.stamps_change_at.unwrap();
    runtime.relabel_times(&crate::ui_controls::Calendar::new(
        later,
        jiff::tz::TimeZone::system(),
    ));
    assert_ne!(runtime.closing_caption().unwrap().0, caption);
    assert!(runtime.stamps_change_at.unwrap() > later);

    // It stays away while anything goes on, or more is to come.
    let request = chat::Request {
        kind: chat::RequestKind::Question,
        id: "ask".into(),
        title: "Which shed?".into(),
        description: String::new(),
        fields: Vec::new(),
        actions: Vec::new(),
        subject: None,
    };
    for change in [
        (|s, _| s.busy = true) as fn(&mut chat::Snapshot, &chat::Request),
        |s, _| s.waiting = true,
        |s, request| s.requests = vec![request.clone()],
        |s, _| s.has_later = true,
    ] {
        let mut changed = published.clone();
        change(&mut changed, &request);
        assert_eq!(install(&mut runtime, &mut changed), None);
        published.generation = changed.generation;
    }
    // Reading an earlier page changes nothing at the end.
    let mut paging = published.clone();
    paging.history_loading = true;
    assert_eq!(install(&mut runtime, &mut paging), Some(caption.clone()));
    published.generation = paging.generation;

    // A chat that runs again by itself still says so.
    let mut scheduled = published.clone();
    scheduled.schedule = chat::Schedule {
        jobs: vec![chat::ScheduledJob {
            id: "loop".into(),
            cron: "17,47 * * * *".into(),
            recurring: true,
            next_at: Some(now + 20 * 60_000),
            ..Default::default()
        }],
        kept: true,
        ..Default::default()
    };
    let caption = install(&mut runtime, &mut scheduled).unwrap();
    assert!(caption.starts_with("Last active "), "{caption}");
    assert!(caption.contains(" · runs again at "), "{caption}");
    published.generation = scheduled.generation;

    // A finish seen here says more, and takes its place.
    published.finished_at = Some(now);
    let caption = install(&mut runtime, &mut published).unwrap();
    assert!(caption.starts_with("Finished "), "{caption}");
}

/// Only the last exchange says when a chat was last at work.
#[test]
fn a_chat_was_last_active_at_the_newest_time_of_its_last_exchange() {
    let item = |id: &str, role, at| {
        let mut item = super::super::tests::item(id, role, super::super::tests::text(id));
        Arc::make_mut(&mut item).at = at;
        item
    };
    use chat::Role::{Assistant, System, User};
    let first = [
        item("ask", User, Some(1)),
        item("answer", Assistant, Some(2)),
    ];
    let last = |rest: Vec<Arc<chat::Item>>| {
        chat::turn_outcome::last_active(&first.iter().cloned().chain(rest).collect::<Vec<_>>())
    };
    assert_eq!(last(vec![]), Some(2));
    // A notice is no work of the conversation's.
    assert_eq!(last(vec![item("notice", System, Some(9))]), Some(2));
    // An answer without a time came after its question.
    assert_eq!(
        last(vec![
            item("next", User, Some(3)),
            item("reply", Assistant, None)
        ]),
        Some(3)
    );
    // The exchange before says nothing of this one.
    assert_eq!(
        last(vec![
            item("next", User, None),
            item("reply", Assistant, None)
        ]),
        None
    );
    // A step seen running here may have stopped long after its last work.
    let mut step = super::super::tests::item(
        "step",
        Assistant,
        ItemContent::Tool {
            name: "Read".into(),
            input: "notes".into(),
            output: String::new(),
            status: chat::ToolStatus::Stopped,
        },
    );
    Arc::make_mut(&mut step).at = Some(9);
    let next = item("next", User, Some(3));
    // One read from history says when it came.
    assert_eq!(last(vec![next.clone(), step.clone()]), Some(9));
    Arc::make_mut(&mut step).started_at = Some(4);
    assert_eq!(last(vec![next, step]), Some(3));
}

fn unknown_turn_snapshot(stopped_by_reader: bool) -> chat::Snapshot {
    chat::Snapshot {
        ready: true,
        generation: 2,
        turn_generation: 1,
        finished_at: Some(42),
        detail: chat::TURN_OUTCOME_UNKNOWN.into(),
        unknown_turn_stopped_by_reader: stopped_by_reader,
        ..Default::default()
    }
}

#[test]
fn a_stop_while_the_turn_is_starting_uses_the_hosts_attribution() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    runtime.install_snapshot(
        Arc::new(chat::Snapshot {
            busy: true,
            generation: 1,
            ..Default::default()
        }),
        None,
    );
    runtime.install_snapshot(Arc::new(unknown_turn_snapshot(true)), None);
    assert!(
        runtime
            .unknown_outcome_text("just now")
            .starts_with("Stopped just now.")
    );
}

#[test]
fn idle_compaction_keeps_the_unknown_outcome_generic() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let mut snapshot = unknown_turn_snapshot(false);
    runtime.install_snapshot(Arc::new(snapshot.clone()), None);
    runtime.install_snapshot(
        Arc::new(chat::Snapshot {
            generation: 3,
            busy: true,
            detail: "Compacting".into(),
            ..snapshot.clone()
        }),
        None,
    );
    snapshot.generation = 4;
    runtime.install_snapshot(Arc::new(snapshot), None);
    assert!(
        runtime
            .unknown_outcome_text("just now")
            .starts_with("This turn ended just now")
    );
}

#[test]
fn a_repeated_turn_generation_carries_no_stop_attribution() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    runtime.install_snapshot(Arc::new(unknown_turn_snapshot(true)), None);
    assert!(
        runtime
            .unknown_outcome_text("just now")
            .starts_with("Stopped just now.")
    );
    runtime.install_snapshot(
        Arc::new(chat::Snapshot {
            generation: 3,
            ..unknown_turn_snapshot(false)
        }),
        None,
    );
    assert!(
        runtime
            .unknown_outcome_text("just now")
            .starts_with("This turn ended just now")
    );
}

#[test]
fn a_reopened_stop_notice_exposes_its_wording_and_button_separately() {
    use super::super::test_support::{a11y_nodes, button_bounds, laid_out};
    use cosmic::iced::{Size, advanced::Layout, mouse};

    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    runtime.install_snapshot(Arc::new(unknown_turn_snapshot(true)), None);
    let when = &runtime
        .finished_stamp
        .as_ref()
        .expect("the restored finish time")
        .when;
    let wording = runtime.unknown_outcome_text(when);
    assert!(wording.starts_with("Stopped "));
    let mut notice = runtime
        .unknown_outcome_notice()
        .expect("the restored notice");
    let renderer = crate::app::tests::headless_renderer();
    let (tree, layout) = laid_out(&mut notice, &renderer, Size::new(640.0, 400.0));
    let nodes =
        notice
            .as_widget()
            .a11y_nodes(Layout::new(&layout), &tree, mouse::Cursor::Unavailable);
    assert!(a11y_nodes(&nodes).any(|node| {
        node.node().role() == iced_accessibility::accesskit::Role::Paragraph
            && node.node().label() == Some(wording.as_str())
    }));
    assert!(button_bounds(&nodes, CHECK_AND_CONTINUE_LABEL).is_some());
    assert!(button_bounds(&nodes, "Scheduled").is_none());

    // When the chat has scheduled work, the unknown-outcome notice also gives
    // a direct route to the Scheduled section alongside Check and continue,
    // and keeps that route even when a draft hides Check and continue.
    Arc::make_mut(&mut runtime.snapshot).schedule = chat::Schedule {
        jobs: vec![chat::ScheduledJob {
            id: "loop".into(),
            cron: "*/10 * * * *".into(),
            recurring: true,
            next_at: Some(chat::now_ms().unwrap() + 10 * 60_000),
            ..Default::default()
        }],
        kept: true,
        ..Default::default()
    };
    let mut scheduled_notice = runtime
        .unknown_outcome_notice()
        .expect("unknown outcome notice with schedule");
    let (tree, layout) = laid_out(&mut scheduled_notice, &renderer, Size::new(640.0, 400.0));
    let nodes = scheduled_notice.as_widget().a11y_nodes(
        Layout::new(&layout),
        &tree,
        mouse::Cursor::Unavailable,
    );
    assert!(button_bounds(&nodes, CHECK_AND_CONTINUE_LABEL).is_some());
    assert!(button_bounds(&nodes, "Scheduled").is_some());

    runtime.composer = widget::text_editor::Content::with_text("Draft").into();
    let mut draft_notice = runtime
        .unknown_outcome_notice()
        .expect("unknown outcome notice with draft and schedule");
    let (tree, layout) = laid_out(&mut draft_notice, &renderer, Size::new(640.0, 400.0));
    let nodes = draft_notice.as_widget().a11y_nodes(
        Layout::new(&layout),
        &tree,
        mouse::Cursor::Unavailable,
    );
    assert!(button_bounds(&nodes, CHECK_AND_CONTINUE_LABEL).is_none());
    assert!(button_bounds(&nodes, "Scheduled").is_some());
}

#[test]
fn conversation_footer_requires_completion_evidence_and_tracks_delegated_waiting() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    assert_eq!(runtime.conversation_status(false).1, "Ready");
    Arc::make_mut(&mut runtime.snapshot).ready = false;
    assert_eq!(runtime.conversation_status(false).1, "Connecting");
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.ready = true;
    snapshot.finished_at = Some(42);
    assert_eq!(runtime.conversation_status(false).1, "Finished");
    // A turn the person stopped says so in the words of its stopped step
    // and marker, with the marker's still glyph rather than the Stop
    // control's, since nothing failed.
    Arc::make_mut(&mut runtime.snapshot).detail = chat::TURN_INTERRUPTED.into();
    assert_eq!(
        runtime.conversation_status(false),
        (Some(Icon::Ended), "Stopped".to_owned())
    );
    Arc::make_mut(&mut runtime.snapshot).detail = "Turn failed".into();
    assert_eq!(runtime.conversation_status(false).1, "Failed");
    Arc::make_mut(&mut runtime.snapshot).detail.clear();
    Arc::make_mut(&mut runtime.snapshot).busy = true;
    assert_ne!(
        runtime.conversation_status(false).1,
        "Finished",
        "old completion cannot mask a new turn"
    );
    Arc::make_mut(&mut runtime.snapshot).error = Some("Earlier history unavailable".into());
    assert_eq!(
        runtime.conversation_status(false).0,
        Some(Icon::AgentWorking)
    );
    Arc::make_mut(&mut runtime.snapshot).waiting = true;
    assert_eq!(
        runtime.conversation_status(false).1,
        "Waiting for your input"
    );
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.waiting = false;
    snapshot.busy = false;
    assert_eq!(runtime.conversation_status(false).1, "Finished with error");
    Arc::make_mut(&mut runtime.snapshot).error = None;
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.subagents.push(native_child_fixture());
    assert_eq!(runtime.conversation_status(false).1, "1 subagent working");
    Arc::make_mut(&mut runtime.snapshot).subagents[0].waiting = true;
    assert_eq!(runtime.conversation_status(false).1, "1 subagent waiting");
    Arc::make_mut(&mut runtime.snapshot).subagents[0].status = chat::ToolStatus::Succeeded;
    assert_eq!(
        runtime.conversation_status(false).1,
        "Finished",
        "terminal children cannot retain waiting state"
    );
    runtime.disconnected = true;
    assert_eq!(runtime.conversation_status(false).1, "Disconnected");
}

#[test]
fn a_stopped_command_is_a_notice_rather_than_the_conversation_state() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let notice = format!(
        "{} systemd-oomd ended it; the agent is still running.",
        chat::failure::COMMAND_OUT_OF_MEMORY
    );
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.busy = true;
    snapshot.detail = "Running command".into();
    let working = runtime.conversation_status(false);
    Arc::make_mut(&mut runtime.snapshot).error = Some(notice);
    assert_eq!(
        runtime.conversation_status(false),
        working,
        "the agent carries on, so its status still says what it is doing"
    );
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.busy = false;
    snapshot.detail.clear();
    snapshot.finished_at = Some(42);
    assert_eq!(runtime.conversation_status(false).1, "Finished");
    Arc::make_mut(&mut runtime.snapshot).finished_at = None;
    assert_eq!(runtime.conversation_status(false).1, "Ready");
    // The agent itself stopping is still the conversation's state.
    Arc::make_mut(&mut runtime.snapshot).error = Some(format!(
        "{} systemd-oomd ended it.",
        chat::failure::PROVIDER_OUT_OF_MEMORY
    ));
    assert_eq!(
        runtime.conversation_status(false),
        (Some(Icon::Error), "Stopped: out of memory".into())
    );
}

#[test]
fn agent_status_counts_only_active_states_and_identifies_the_current_failure() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    for (index, status) in [
        chat::ToolStatus::Running,
        chat::ToolStatus::Running,
        chat::ToolStatus::Waiting,
        chat::ToolStatus::Failed,
        chat::ToolStatus::Stopped,
        chat::ToolStatus::Ended,
        chat::ToolStatus::Succeeded,
    ]
    .into_iter()
    .enumerate()
    {
        let mut child = native_child_fixture();
        child.id = format!("child-{index}");
        child.status = status;
        child.waiting = index == 1;
        child.description = "Check restart safety".into();
        snapshot.subagents.push(child);
    }
    assert_eq!(
        runtime.conversation_status(false).1,
        "1 subagent working · 1 waiting · 1 waiting on background work · 1 failed: Check restart safety"
    );
    assert_eq!(
        runtime.conversation_status_with_failures(false, false).1,
        "1 subagent working · 1 waiting · 1 waiting on background work"
    );
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot
        .subagents
        .retain(|agent| agent.status == chat::ToolStatus::Failed);
    assert_eq!(
        runtime.timeline_activity(false, None),
        Some((Icon::Error, "1 failed: Check restart safety".into()))
    );
}

#[test]
fn status_failure_button_opens_the_exact_transcript_and_multiple_failures_open_a_filtered_chooser()
{
    use iced::advanced::clipboard;
    use iced::runtime::user_interface::{Cache, UserInterface};
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let mut app = crate::app::tests::context_inspector_test_app(true);
    runtime.target.card = app.workspace.focused().unwrap();
    let target = runtime.target;
    let mut failed = native_child_fixture();
    failed.status = chat::ToolStatus::Failed;
    failed.description = "Check restart safety".into();
    failed.detail = format!("The soak test crashed\n{}", "trace ".repeat(400));
    Arc::make_mut(&mut runtime.snapshot).subagents.push(failed);
    let mut renderer = crate::app::tests::headless_renderer();
    let mut ui = UserInterface::build(
        activity_row(
            TurnStateGlyph::Icon(Icon::Error),
            String::new(),
            None,
            runtime.agent_failure_control(),
        ),
        iced::Size::new(800.0, 36.0),
        Cache::new(),
        &mut renderer,
    );
    let nodes = ui.a11y_nodes(iced::mouse::Cursor::Unavailable);
    let bounds = a11y_nodes(&nodes)
        .find(|node| node.node().label() == Some("Open failed subagent: Check restart safety"))
        .and_then(|node| node.node().bounds())
        .expect("an actionable named failure");
    let described = |nodes: &iced_accessibility::A11yTree, name: &str| {
        a11y_nodes(nodes)
            .find(|node| node.node().label() == Some(name))
            .and_then(|node| node.node().description().map(str::to_owned))
            .expect("a described failure")
    };
    // It describes itself by the start of the error, not all of it.
    let said = described(&nodes, "Open failed subagent: Check restart safety");
    assert!(said.starts_with("The soak test crashed"), "{said}");
    assert!(said.chars().count() <= FAILURE_SPOKEN_CHARS + 1, "{said}");
    let pointer = iced::Point::new(
        (bounds.x0 + bounds.x1) as f32 / 2.0,
        (bounds.y0 + bounds.y1) as f32 / 2.0,
    );
    let mut messages = Vec::new();
    ui.update(
        &[
            iced::Event::Mouse(iced::mouse::Event::CursorMoved { position: pointer }),
            iced::Event::Mouse(iced::mouse::Event::ButtonPressed(iced::mouse::Button::Left)),
            iced::Event::Mouse(iced::mouse::Event::ButtonReleased(
                iced::mouse::Button::Left,
            )),
        ],
        iced::mouse::Cursor::Available(pointer),
        &mut renderer,
        &mut clipboard::Null,
        &mut messages,
    );
    drop(ui);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    let select = messages
        .into_iter()
        .find_map(|message| match message {
            Message::ChatUi(action @ Action::SelectSubagent(..)) => Some(action),
            _ => None,
        })
        .expect("failure click selects a transcript");
    drop(app.handle_chat_ui(select));
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(runtime.selected_subagent.as_deref(), Some("native-child"));
    let mut second = runtime.snapshot.subagents[0].clone();
    second.id = "second-failure".into();
    Arc::make_mut(&mut runtime.snapshot).subagents.push(second);
    // Several failures are listed together in the inspector's Agents
    // section, which the control opens.
    let runtime = app.chat_runtime(target).unwrap();
    let mut ui = UserInterface::build(
        activity_row(
            TurnStateGlyph::Icon(Icon::Error),
            String::new(),
            None,
            runtime.agent_failure_control(),
        ),
        iced::Size::new(800.0, 36.0),
        Cache::new(),
        &mut renderer,
    );
    let nodes = ui.a11y_nodes(iced::mouse::Cursor::Unavailable);
    let bounds = a11y_nodes(&nodes)
        .find(|node| node.node().label() == Some("Show 2 failed subagents in the inspector"))
        .and_then(|node| node.node().bounds())
        .expect("a control naming both failures");
    let said = described(&nodes, "Show 2 failed subagents in the inspector");
    assert!(
        said.starts_with("First: Check restart safety: The soak test crashed"),
        "{said}"
    );
    assert_eq!(said.matches("The soak test").count(), 1, "{said}");
    let pointer = iced::Point::new(
        (bounds.x0 + bounds.x1) as f32 / 2.0,
        (bounds.y0 + bounds.y1) as f32 / 2.0,
    );
    let mut messages = Vec::new();
    ui.update(
        &[
            iced::Event::Mouse(iced::mouse::Event::CursorMoved { position: pointer }),
            iced::Event::Mouse(iced::mouse::Event::ButtonPressed(iced::mouse::Button::Left)),
            iced::Event::Mouse(iced::mouse::Event::ButtonReleased(
                iced::mouse::Button::Left,
            )),
        ],
        iced::mouse::Cursor::Available(pointer),
        &mut renderer,
        &mut clipboard::Null,
        &mut messages,
    );
    drop(ui);
    let show = messages
        .into_iter()
        .find_map(|message| match message {
            Message::ChatUi(
                action @ Action::ShowInInspector(_, crate::app::context_sections::Section::Agents),
            ) => Some(action),
            _ => None,
        })
        .expect("the control shows the failures in the inspector");
    app.context_sections
        .set_open(crate::app::context_sections::Section::Agents, false);
    drop(app.handle_chat_ui(show));
    assert!(
        app.context_sections
            .is_open(crate::app::context_sections::Section::Agents)
    );
    assert!(app.pane_inspectors.is_open(target.card));
}

/// The time beside "Responding" counts from the message that asked for the
/// turn, and is left out where the agent began the turn by itself.
#[test]
fn a_turn_that_only_writes_counts_from_the_message_that_began_it() {
    use crate::app::chat_ui::tests::publish_runtime;

    let said = |id: &str, role: chat::Role, at: u64| {
        Arc::new(chat::Item {
            id: id.into(),
            role,
            content: ItemContent::Text {
                text: id.into(),
                thinking: false,
                phase: chat::Phase::Final,
            },
            started_at: Some(at),
            at: Some(at),
        })
    };
    let (mut runtime, handle) = frame_cost::live_runtime(&[]);
    let counts = |runtime: &Runtime| {
        let (glyph, label) = runtime.closing_activity(false, None).expect("it works");
        let (shown, _) = runtime
            .closing_line(glyph, label, false, None)
            .expect("no row says so");
        runtime.closing_elapsed(shown).is_some()
    };

    publish_runtime(&mut runtime, &handle, |snapshot| {
        snapshot.ready = true;
        snapshot.busy = true;
        snapshot.turn_generation = 1;
        snapshot.items.push(said("ask", chat::Role::User, 10_000));
    });
    assert_eq!(runtime.turn_began, Some(10_000), "nothing is written yet");
    assert!(counts(&runtime));
    publish_runtime(&mut runtime, &handle, |snapshot| {
        snapshot
            .items
            .push(said("answer", chat::Role::Assistant, 20_000));
    });
    assert_eq!(runtime.turn_began, Some(10_000), "the same turn goes on");
    assert!(counts(&runtime));

    publish_runtime(&mut runtime, &handle, |snapshot| snapshot.busy = false);
    assert_eq!(runtime.turn_began, None);

    // Woken by itself, with an old message and its answer above.
    publish_runtime(&mut runtime, &handle, |snapshot| {
        snapshot.busy = true;
        snapshot.turn_generation = 2;
    });
    assert_eq!(runtime.turn_began, None);
    assert!(!counts(&runtime));

    // The next message and the first words of its answer come at once.
    publish_runtime(&mut runtime, &handle, |snapshot| {
        snapshot.turn_generation = 3;
        snapshot.items.push(said("next", chat::Role::User, 50_000));
        snapshot
            .items
            .push(said("reply", chat::Role::Assistant, 52_000));
    });
    assert_eq!(runtime.turn_began, Some(50_000));
}

/// A message stopped before it had an answer began neither the turn after it
/// nor one the agent begins by itself, and what ran in the background says it
/// finished without having asked for anything.
#[test]
fn a_turn_counts_neither_from_a_stopped_message_nor_from_a_notice() {
    use crate::app::chat_ui::tests::publish_runtime;

    let user = |id: &str, content: ItemContent, at: u64| {
        Arc::new(chat::Item {
            id: id.into(),
            role: chat::Role::User,
            content,
            started_at: Some(at),
            at: Some(at),
        })
    };
    let asks = |id: &str, at: u64| {
        let content = ItemContent::Text {
            text: id.into(),
            thinking: false,
            phase: chat::Phase::Final,
        };
        user(id, content, at)
    };
    let (mut runtime, handle) = frame_cost::live_runtime(&[]);
    publish_runtime(&mut runtime, &handle, |snapshot| {
        snapshot.ready = true;
        snapshot.busy = true;
        snapshot.turn_generation = 1;
        snapshot.items.push(asks("stopped", 10_000));
    });
    assert_eq!(runtime.turn_began, Some(10_000));
    publish_runtime(&mut runtime, &handle, |snapshot| snapshot.busy = false);

    // The turn begins before its message is here.
    publish_runtime(&mut runtime, &handle, |snapshot| {
        snapshot.busy = true;
        snapshot.turn_generation = 2;
    });
    assert_eq!(runtime.turn_began, None);
    publish_runtime(&mut runtime, &handle, |snapshot| {
        snapshot.items.push(asks("again", 610_000));
    });
    assert_eq!(runtime.turn_began, Some(610_000));

    // Taken from the queue once that was answered, in the same turn.
    publish_runtime(&mut runtime, &handle, |snapshot| {
        let mut answer = Arc::unwrap_or_clone(asks("answer", 620_000));
        answer.role = chat::Role::Assistant;
        snapshot.items.push(Arc::new(answer));
    });
    assert_eq!(runtime.turn_began, Some(610_000));
    publish_runtime(&mut runtime, &handle, |snapshot| {
        snapshot.items.push(asks("queued", 900_000));
    });
    assert_eq!(runtime.turn_began, Some(900_000));

    // A whole turn missed, and then one the agent begins by itself.
    publish_runtime(&mut runtime, &handle, |snapshot| {
        snapshot.busy = false;
        snapshot.turn_generation = 3;
        snapshot.items.push(asks("missed", 910_000));
    });
    publish_runtime(&mut runtime, &handle, |snapshot| {
        snapshot.busy = true;
        snapshot.turn_generation = 4;
    });
    assert_eq!(runtime.turn_began, None);
    // An older page brings a message from before all that is shown.
    publish_runtime(&mut runtime, &handle, |snapshot| {
        snapshot.items.retain(|item| !item.reader_message());
    });
    publish_runtime(&mut runtime, &handle, |snapshot| {
        snapshot.items.insert(0, asks("older", 5_000));
    });
    assert_eq!(runtime.turn_began, None);

    // Opened at rest with its one message, long answered or not.
    let (mut runtime, handle) = frame_cost::live_runtime(&[]);
    publish_runtime(&mut runtime, &handle, |snapshot| {
        snapshot.ready = true;
        snapshot.items.push(asks("old", 10_000));
    });
    publish_runtime(&mut runtime, &handle, |snapshot| {
        snapshot.busy = true;
        snapshot.turn_generation = 1;
    });
    assert_eq!(runtime.turn_began, None);

    let (mut runtime, handle) = frame_cost::live_runtime(&[]);
    publish_runtime(&mut runtime, &handle, |snapshot| {
        snapshot.ready = true;
        snapshot.busy = true;
        snapshot.turn_generation = 1;
    });
    publish_runtime(&mut runtime, &handle, |snapshot| {
        let notice = ItemContent::Delivery {
            kind: chat::DeliveryKind::Notice,
            from: String::new(),
            sender: String::new(),
            summary: "Background command finished".into(),
            body: String::new(),
        };
        snapshot.items.push(user("notice", notice, 600_000));
    });
    assert_eq!(runtime.turn_began, None);
}

#[test]
fn long_activity_remains_one_line_in_a_narrow_pane() {
    let renderer = crate::app::tests::headless_renderer();
    let mut row = activity_row(
        TurnStateGlyph::Spinner,
        "7 subagents working\n1 waiting on background work · ".repeat(20),
        None,
        None,
    );
    let (_, node) = laid_out(&mut row, &renderer, iced::Size::new(240.0, 200.0));
    assert_eq!(node.size().width, 240.0);
    assert!(
        node.size().height < 30.0,
        "status wrapped: {:?}",
        node.size()
    );
}

#[test]
fn contentless_thinking_draws_no_row_and_leaves_the_working_indicator_in_place() {
    let item = |id: &str, role, content| chat::Item {
        id: id.into(),
        role,
        content,
        started_at: Some(1_000),
        at: Some(2_000),
    };
    let command = |id: &str, status| {
        item(
            id,
            chat::Role::Assistant,
            ItemContent::Command {
                label: String::new(),
                command: "cargo test".into(),
                working_directory: "/project".into(),
                action: chat::CommandAction::Run,
                status,
                exit_code: None,
                duration_ms: None,
                output: String::new(),
            },
        )
    };
    // What Claude sends for most thinking: a signature and no text.
    let thought = item(
        "thought",
        chat::Role::Assistant,
        ItemContent::Text {
            text: String::new(),
            thinking: true,
            phase: chat::Phase::Commentary,
        },
    );
    let prompt = item(
        "prompt",
        chat::Role::User,
        ItemContent::Text {
            text: "Run the tests".into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
    );
    let regroup = |runtime: &mut Runtime| {
        runtime.turns = turn::group(
            &runtime.snapshot.items,
            &runtime.asked_after,
            crate::app::chat_ui::Presentations(&runtime.cache),
        )
        .into();
    };
    let (mut runtime, _handle) =
        frame_cost::live_runtime(&[prompt, command("c1", chat::ToolStatus::Succeeded), thought]);
    Arc::make_mut(&mut runtime.snapshot).busy = true;
    regroup(&mut runtime);
    let placed = |runtime: &Runtime| {
        runtime
            .turns
            .iter()
            .flat_map(|turn| turn.steps.iter().chain(&turn.prose))
            .map(|placed| placed.index)
            .collect::<Vec<_>>()
    };
    // While the agent thinks with nothing to show, the thought draws no row
    // and nothing in the transcript claims the work, so the closing line
    // keeps its glyph and says the agent is thinking.
    assert_eq!(placed(&runtime), [1], "the thought has no row");
    assert!(!runtime.work_shown(None));
    let (glyph, label) = runtime
        .timeline_activity(false, None)
        .expect("the lead is working");
    assert_eq!(
        runtime.closing_line(glyph, label, false, None),
        Some((TurnStateGlyph::Spinner, "Thinking".to_owned()))
    );

    // The next command joins the one before the thought: one group.
    Arc::make_mut(&mut runtime.snapshot)
        .items
        .push(Arc::new(command("c2", chat::ToolStatus::Running)));
    regroup(&mut runtime);
    assert_eq!(runtime.turns.len(), 1);
    assert_eq!(
        runtime.turns[0]
            .steps
            .iter()
            .map(|step| step.index)
            .collect::<Vec<_>>(),
        [1, 3]
    );
    assert_eq!(placed(&runtime), [1, 3]);
    assert_eq!(
        runtime.strip_status(&runtime.turns[0]),
        Some(chat::ToolStatus::Running.into())
    );
}

#[test]
fn a_working_turn_shows_one_activity_indicator_on_its_newest_live_row() {
    use iced::advanced::{layout, widget::Tree};
    let item = |id: &str, role, content| chat::Item {
        id: id.into(),
        role,
        content,
        started_at: Some(1_000),
        at: Some(2_000),
    };
    let command = |id: &str, status| {
        item(
            id,
            chat::Role::Assistant,
            ItemContent::Command {
                label: String::new(),
                command: "cargo test".into(),
                working_directory: "/project".into(),
                action: chat::CommandAction::Run,
                status,
                exit_code: None,
                duration_ms: None,
                output: String::new(),
            },
        )
    };
    // A thought with words to show is a row of its own; one with nothing to
    // read is not (see the test below).
    let thought = item(
        "thought",
        chat::Role::Assistant,
        ItemContent::Text {
            text: "**Checking the results**".into(),
            thinking: true,
            phase: chat::Phase::Commentary,
        },
    );
    let prompt = item(
        "prompt",
        chat::Role::User,
        ItemContent::Text {
            text: "Run the tests".into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
    );
    let regroup = |runtime: &mut Runtime| {
        runtime.turns = turn::group(
            &runtime.snapshot.items,
            &runtime.asked_after,
            crate::app::chat_ui::Presentations(&runtime.cache),
        )
        .into();
    };
    let done = command("c0", chat::ToolStatus::Succeeded);
    let running = command("c1", chat::ToolStatus::Running);
    let (mut runtime, _handle) = frame_cost::live_runtime(&[
        prompt.clone(),
        done.clone(),
        running.clone(),
        thought.clone(),
    ]);
    Arc::make_mut(&mut runtime.snapshot).busy = true;
    regroup(&mut runtime);
    let closing = |runtime: &Runtime| {
        let (glyph, label) = runtime
            .timeline_activity(false, None)
            .expect("the lead is working");
        runtime.closing_line(glyph, label, false, None)
    };
    let blank = None;
    let turn = runtime.turns.last().unwrap();
    // Two commands with one still running while the agent thinks: the thought
    // is the newest work, listed in the closed multi-step strip, so the strip
    // carries the indicator and no redundant closing row is emitted.
    assert_eq!(turn.glyph(), Some(chat::ToolStatus::Running.into()));
    assert!(!turn.summary.contains(" · working"));
    assert_eq!(
        runtime.strip_status(turn),
        Some(chat::ToolStatus::Running.into())
    );
    // Open, the thought's own row spins, and the strip leaves it to it.
    runtime.tool_groups_expanded = true;
    assert_eq!(
        runtime.strip_status(runtime.turns.last().unwrap()),
        Some(disclosure::Status::Working)
    );
    runtime.tool_groups_expanded = false;
    assert!(runtime.work_shown(None));
    assert_eq!(closing(&runtime), blank);
    assert!(
        runtime
            .closing_row(Icon::AgentWorking, "Thinking".into(), None, None)
            .is_none(),
        "no phantom blank row is emitted when the newest step already spins"
    );
    assert_eq!(
        runtime.step_status(&runtime.snapshot.items[2]),
        None,
        "a step inside a strip leaves the indicator to the strip"
    );

    // A closing line that says more than the row keeps its words and carries
    // a calm leading working dot aligned with every other turn-state row.
    Arc::make_mut(&mut runtime.snapshot).subagents = vec![native_child_fixture()];
    assert_eq!(
        closing(&runtime),
        Some((TurnStateGlyph::WorkingDot, "1 subagent working".to_owned()))
    );
    {
        use iced::advanced::Layout;
        let renderer = crate::app::tests::headless_renderer();
        let (glyph, label) = runtime.timeline_activity(false, None).unwrap();
        let mut element = runtime
            .closing_row(glyph, label.clone(), None, None)
            .expect("extra subagent activity renders a closing row");
        let (tree, node) = laid_out(&mut element, &renderer, iced::Size::new(400.0, 200.0));
        let accessible = element.as_widget().a11y_nodes(
            Layout::new(&node),
            &tree,
            iced::mouse::Cursor::Unavailable,
        );
        assert!(a11y_nodes(&accessible).any(|node| node.node().label() == Some(label.as_str())));
    }
    Arc::make_mut(&mut runtime.snapshot).subagents.clear();

    // A generic provider detail ("Claude is working") beside a running tool
    // row is suppressed instead of drawing an un-iconed orphan line.
    let running_tool = item(
        "t1",
        chat::Role::Assistant,
        ItemContent::Tool {
            name: "Subagent".into(),
            input: "{}".into(),
            output: String::new(),
            status: chat::ToolStatus::Running,
        },
    );
    {
        let (mut tool_rt, _tool_handle) = frame_cost::live_runtime(&[prompt.clone(), running_tool]);
        {
            let snap = Arc::make_mut(&mut tool_rt.snapshot);
            snap.busy = true;
            snap.detail = "Claude is working".into();
        }
        regroup(&mut tool_rt);
        assert!(tool_rt.work_shown(None));
        let (glyph, label) = tool_rt.timeline_activity(false, None).unwrap();
        assert_eq!(tool_rt.closing_line(glyph, label, false, None), None);
        // Compacting or stopping is distinct and stays visible with a leading dot.
        {
            let snap = Arc::make_mut(&mut tool_rt.snapshot);
            snap.compacting = true;
            snap.detail = "Claude is compacting the chat".into();
        }
        let (glyph, label) = tool_rt.timeline_activity(false, None).unwrap();
        assert_eq!(
            tool_rt.closing_line(glyph, label, false, None),
            Some((
                TurnStateGlyph::WorkingDot,
                "Claude is compacting the chat".to_owned()
            ))
        );
        // So does a request the provider makes again, as with no network.
        let again = chat::trying_again("Can't reach Claude", 3, 10);
        {
            let snap = Arc::make_mut(&mut tool_rt.snapshot);
            snap.compacting = false;
            snap.detail = again.clone();
        }
        let (glyph, label) = tool_rt.timeline_activity(false, None).unwrap();
        assert_eq!(
            tool_rt.closing_line(glyph, label, false, None),
            Some((TurnStateGlyph::WorkingDot, again.clone()))
        );
        // Also where the reply it was writing would read as "Responding".
        let reply = item(
            "reply",
            chat::Role::Assistant,
            ItemContent::Text {
                text: "Half an".into(),
                thinking: false,
                phase: chat::Phase::Final,
            },
        );
        Arc::make_mut(&mut tool_rt.snapshot)
            .items
            .push(Arc::new(reply));
        let (_, label) = tool_rt.timeline_activity(false, None).unwrap();
        assert_eq!(label, again);
    }

    // The command left running in the background while the agent goes
    // on, after saying so, to newer steps: one group per stretch of tools,
    // and only the newest work carries the indicator, whichever group
    // holds it.
    let said = item(
        "said",
        chat::Role::Assistant,
        ItemContent::Text {
            text: "The tests run in the background.".into(),
            thinking: false,
            phase: chat::Phase::Commentary,
        },
    );
    let next = command("c2", chat::ToolStatus::Running);
    Arc::make_mut(&mut runtime.snapshot)
        .items
        .extend([Arc::new(said), Arc::new(next.clone())]);
    regroup(&mut runtime);
    assert_eq!(runtime.turns.len(), 2);
    let (older, newer) = (&runtime.turns[0], &runtime.turns[1]);
    assert_eq!(older.glyph(), Some(chat::ToolStatus::Running.into()));
    assert_eq!(
        runtime.strip_status(older),
        Some(disclosure::Status::Working)
    );
    assert_eq!(
        runtime.strip_status(newer),
        Some(chat::ToolStatus::Running.into())
    );
    assert_eq!(closing(&runtime), blank);

    // Between steps nothing in the transcript is live, so the closing
    // line says what the agent is doing, and no strip spins beside it.
    Arc::make_mut(&mut runtime.snapshot).items[5] =
        Arc::new(command("c2", chat::ToolStatus::Succeeded));
    regroup(&mut runtime);
    assert!(!runtime.work_shown(None));
    assert!(
        runtime
            .turns
            .iter()
            .all(|turn| runtime.strip_status(turn) != Some(chat::ToolStatus::Running.into()))
    );
    assert_eq!(
        closing(&runtime),
        Some((TurnStateGlyph::Spinner, "Working".to_owned()))
    );

    // Once the lead is idle, the background command's group is the work
    // still under way.
    Arc::make_mut(&mut runtime.snapshot).busy = false;
    assert_eq!(
        runtime.strip_status(&runtime.turns[0]),
        Some(chat::ToolStatus::Running.into())
    );
    assert_eq!(
        runtime.strip_status(&runtime.turns[1]),
        Some(chat::ToolStatus::Succeeded.into())
    );

    // Once subagents work after the lead has finished, the closing line
    // spins for them and the background command's group keeps its glyph.
    Arc::make_mut(&mut runtime.snapshot).subagents = vec![native_child_fixture()];
    assert!(runtime.closing_spins());
    assert_eq!(
        runtime.strip_status(&runtime.turns[0]),
        Some(disclosure::Status::Working)
    );
    Arc::make_mut(&mut runtime.snapshot).subagents.clear();

    // A running coordination card states its run in words, so while the
    // lead waits on it the closing line carries the indicator.
    {
        let spawn = item(
            "spawn",
            chat::Role::Assistant,
            ItemContent::Tool {
                name: "Agent".into(),
                input: serde_json::json!({
                    "subagent_type": "reviewer",
                    "description": "Review the change",
                    "prompt": "Review the change"
                })
                .to_string(),
                output: String::new(),
                status: chat::ToolStatus::Running,
            },
        );
        let (mut waiting, handle) = frame_cost::live_runtime(&[prompt.clone(), spawn.clone()]);
        Arc::make_mut(&mut waiting.snapshot).busy = true;
        regroup(&mut waiting);
        assert!(
            waiting.cache["spawn"]
                .coordination
                .as_deref()
                .is_some_and(Coordinated::is_card)
        );
        assert!(!waiting.work_shown(None));
        let (glyph, label) = waiting.timeline_activity(false, None).unwrap();
        assert_eq!(
            waiting
                .closing_line(glyph, label, false, None)
                .map(|(g, _)| g),
            Some(TurnStateGlyph::Spinner)
        );

        // The same holds in a subagent's own transcript, whose cards are
        // drawn from its own cache.
        let agent = chat::Subagent {
            items: vec![Arc::new(chat::Item {
                id: "child-spawn".into(),
                ..spawn
            })],
            status: chat::ToolStatus::Running,
            ..native_child_fixture()
        };
        Arc::make_mut(&mut waiting.snapshot)
            .subagents
            .push(agent.clone());
        waiting.selected_subagent = Some(agent.id.clone());
        let mut published = (*waiting.snapshot).clone();
        published.generation += 1;
        handle.publish_delta_snapshot_for_test(published);
        waiting.refresh();
        let snapshot = waiting.snapshot.clone();
        waiting.prepare_child_cache(&snapshot);
        preparation::drain_fixture(&mut waiting);
        assert!(
            waiting.child_cache["child-spawn"]
                .coordination
                .as_deref()
                .is_some_and(Coordinated::is_card)
        );
        assert!(!waiting.work_shown(Some(&agent)));
        assert_eq!(
            waiting
                .closing_line(Icon::AgentWorking, "Working".into(), false, Some(&agent))
                .map(|(g, _)| g),
            Some(TurnStateGlyph::Spinner)
        );
    }

    // In a subagent's own transcript steps stand alone, and only the
    // newest one carries the indicator.
    let mut agent = chat::Subagent {
        id: "child".into(),
        items: vec![Arc::new(running.clone())],
        ..native_child_fixture()
    };
    Arc::make_mut(&mut runtime.snapshot)
        .subagents
        .push(agent.clone());
    runtime.selected_subagent = Some("child".into());
    assert_eq!(
        runtime.step_status(&running),
        Some(chat::ToolStatus::Running)
    );
    assert!(runtime.work_shown(Some(&agent)));
    agent.items.push(Arc::new(thought.clone()));
    Arc::make_mut(&mut runtime.snapshot).subagents[0] = agent.clone();
    assert_eq!(runtime.step_status(&running), None);
    assert!(runtime.work_shown(Some(&agent)));
    assert_eq!(
        runtime.closing_line(Icon::AgentWorking, "Thinking".into(), false, Some(&agent)),
        blank
    );

    // Every turn-state row shares the exact same timeline row height.
    let renderer = crate::app::tests::headless_renderer();
    let height = |mut element: Element<'_, Message>| {
        let mut tree = Tree::new(element.as_widget());
        element
            .as_widget_mut()
            .layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(400.0, 200.0)),
            )
            .size()
            .height
    };
    assert_eq!(
        height(activity_row(
            TurnStateGlyph::Spinner,
            "Thinking".into(),
            None,
            None
        )),
        height(activity_row(
            TurnStateGlyph::WorkingDot,
            "1 subagent working".into(),
            None,
            None
        ))
    );
    assert_eq!(
        height(activity_row(
            TurnStateGlyph::Spinner,
            "Thinking".into(),
            None,
            None
        )),
        height(turn_state_row(
            TurnStateGlyph::Icon(Icon::Check),
            "Finished 10 min ago".into(),
            None,
            None,
            None
        ))
    );
}

#[test]
fn timeline_activity_follows_real_work_and_settles_into_the_finished_stamp() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let activity = |runtime: &Runtime| runtime.timeline_activity(false, None);
    // Nothing runs, so nothing is said.
    assert_eq!(activity(&runtime), None);
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.ready = true;
    snapshot.busy = true;
    snapshot.detail = "Reviewing changes".into();
    let items = runtime.snapshot.items.len();
    assert_eq!(
        activity(&runtime),
        Some((Icon::AgentWorking, "Reviewing changes".into()))
    );
    // Subagents are counted beside the parent's own work, and the row is
    // derived, never appended to the conversation.
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.subagents = vec![native_child_fixture(), native_child_fixture()];
    snapshot.subagents[1].id = "second-child".into();
    assert_eq!(
        activity(&runtime),
        Some((
            Icon::AgentWorking,
            "Reviewing changes · 2 subagents working".into()
        ))
    );
    assert_eq!(runtime.snapshot.items.len(), items);
    Arc::make_mut(&mut runtime.snapshot).busy = false;
    assert_eq!(
        activity(&runtime),
        Some((Icon::AgentWorking, "2 subagents working".into()))
    );
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.subagents[0].waiting = true;
    snapshot.subagents[1].status = chat::ToolStatus::Succeeded;
    assert_eq!(
        activity(&runtime),
        Some((Icon::AgentWaiting, "1 subagent waiting".into()))
    );
    Arc::make_mut(&mut runtime.snapshot).waiting = true;
    assert_eq!(
        activity(&runtime).map(|(glyph, _)| glyph),
        Some(Icon::AgentWaiting)
    );

    // The selected subagent's own work closes its transcript.
    let mut child = native_child_fixture();
    child.detail = "Reading the parser".into();
    assert_eq!(
        runtime.timeline_activity(false, Some(&child)),
        Some((Icon::AgentWorking, "Reading the parser".into()))
    );
    child.status = chat::ToolStatus::Succeeded;
    assert_eq!(runtime.timeline_activity(false, Some(&child)), None);

    // Where the transcript already says what is happening, or the end of
    // the conversation is not shown, there is no row.
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.waiting = false;
    snapshot.busy = true;
    assert!(activity(&runtime).is_some());
    assert_eq!(runtime.timeline_activity(true, None), None);
    Arc::make_mut(&mut runtime.snapshot).has_later = true;
    assert_eq!(activity(&runtime), None);
    Arc::make_mut(&mut runtime.snapshot).has_later = false;
    runtime.disconnected = true;
    assert_eq!(activity(&runtime), None);
    runtime.disconnected = false;

    // Once work ends the row goes, and the stamp says how the turn ended.
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.busy = false;
    snapshot.subagents.clear();
    snapshot.finished_at = Some(42);
    snapshot.detail = "Turn interrupted".into();
    assert_eq!(activity(&runtime), None);
    assert_eq!(runtime.finished_outcome().label(), "Stopped");
    Arc::make_mut(&mut runtime.snapshot).detail.clear();
    assert_eq!(runtime.finished_outcome().label(), "Finished");
    Arc::make_mut(&mut runtime.snapshot).error = Some("Provider failed".into());
    assert_eq!(runtime.finished_outcome().label(), "Finished with error");
    // Once stamped, how the turn ended stays put through later notices
    // and errors that are not about it.
    runtime.finished_stamp = Some(FinishedStamp {
        at: 42,
        when: "5 min ago".into(),
        full: "Thursday, November 5, 2026 at 12:00".into(),
        outcome: super::TurnOutcome::Stopped,
    });
    Arc::make_mut(&mut runtime.snapshot).detail = "Reconnected".into();
    runtime.error = Some("Could not change the model".into());
    assert_eq!(runtime.finished_outcome().label(), "Stopped");
    // The caption says when, once.
    assert_eq!(
        runtime.closing_caption(),
        Some((
            "Stopped 5 min ago".into(),
            "Thursday, November 5, 2026 at 12:00".into()
        ))
    );
    Arc::make_mut(&mut runtime.snapshot).items.clear();
    // Choosing a model is not a message on its way: it neither reads as
    // sending nor takes the stamp away. A message does.
    runtime.error = None;
    let model = Command::SetModel {
        model: "haiku".into(),
        reasoning: None,
    };
    let pending = commands::PendingCommand::new(1, &model);
    let snapshot = runtime.snapshot.clone();
    assert!(runtime.commands.push(pending, model, &snapshot).is_some());
    assert!(!runtime.sending());
    assert_eq!(activity(&runtime), None);
    runtime.commands = commands::Commands::default();
    // A message for the provider's queue, given while the agent works, is
    // listed in the queue docked on the composer, which says it is on its
    // way. The closing row does not say so again: it keeps saying what the
    // agent does, and nothing once the agent is idle.
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.busy = true;
    snapshot.detail = "Reading the parser".into();
    let snapshot = runtime.snapshot.clone();
    let message = Command::Prompt {
        text: "next".into(),
        attachments: Vec::new(),
        mode: PromptMode::Queue,
    };
    let mut pending = commands::PendingCommand::new(1, &message);
    pending.outgoing = Some(commands::Outgoing::new(
        "next".into(),
        Vec::new(),
        PromptMode::Queue,
        &snapshot,
    ));
    assert!(runtime.commands.push(pending, message, &snapshot).is_some());
    assert!(runtime.sending() && runtime.queue_sending());
    assert_eq!(
        runtime.closing_activity(false, None),
        Some((Icon::AgentWorking, "Reading the parser".into()))
    );
    Arc::make_mut(&mut runtime.snapshot).busy = false;
    assert_eq!(runtime.closing_activity(false, None), None);
    // Views of the chat without its composer, such as the workspace
    // switcher, still say it.
    assert_eq!(
        activity(&runtime),
        Some((Icon::AgentWorking, "Sending".into()))
    );
    assert_eq!(runtime.conversation_status_base(false).1, "Sending");
    // A message sent now is drawn in the transcript as on its way.
    runtime.commands = commands::Commands::default();
    let message = Command::Prompt {
        text: "now".into(),
        attachments: Vec::new(),
        mode: PromptMode::Send,
    };
    let snapshot = runtime.snapshot.clone();
    let mut pending = commands::PendingCommand::new(2, &message);
    pending.outgoing = Some(commands::Outgoing::new(
        "now".into(),
        Vec::new(),
        PromptMode::Send,
        &snapshot,
    ));
    assert!(runtime.commands.push(pending, message, &snapshot).is_some());
    assert!(runtime.sending() && !runtime.queue_sending());
    assert_eq!(activity(&runtime), None);
}

#[test]
fn conversation_tab_marks_only_the_main_conversations_own_state() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let state = |runtime: &Runtime| runtime.parent_tab_state().map(|(glyph, _)| glyph);
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.ready = true;
    snapshot.subagents = vec![native_child_fixture()];
    // A subagent working or waiting is said on its own tab, not here.
    assert_eq!(state(&runtime), None);
    Arc::make_mut(&mut runtime.snapshot).subagents[0].waiting = true;
    assert_eq!(state(&runtime), None);
    // The main conversation's own work, question and failure are.
    Arc::make_mut(&mut runtime.snapshot).busy = true;
    assert_eq!(state(&runtime), Some(Icon::AgentWorking));
    Arc::make_mut(&mut runtime.snapshot).waiting = true;
    assert_eq!(state(&runtime), Some(Icon::AgentWaiting));
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.busy = false;
    snapshot.waiting = false;
    snapshot.subagents.clear();
    snapshot.finished_at = Some(42);
    // A turn that ended well needs no mark; one that failed does.
    assert_eq!(state(&runtime), None);
    Arc::make_mut(&mut runtime.snapshot).detail = "Turn interrupted".into();
    assert_eq!(state(&runtime), None);
    Arc::make_mut(&mut runtime.snapshot).detail = "Turn failed".into();
    assert_eq!(
        runtime.parent_tab_state(),
        Some((Icon::Error, "Failed".to_owned()))
    );
}

#[test]
fn an_agent_on_its_background_work_is_reported_without_asking_for_the_user() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let mut child = native_child_fixture();
    child.status = chat::ToolStatus::Waiting;
    assert_eq!(
        runtime.native_child_status(&child),
        "Waiting on background work"
    );
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.subagents.push(child);
    snapshot.finished_at = Some(42);
    let (glyph, label) = runtime.conversation_status(false);
    assert!(
        label.contains("1 subagent waiting on background work"),
        "{label}"
    );
    assert!(!label.contains("Waiting for you"), "{label}");
    assert!(!label.contains("Finished"), "{label}");
    // Neither working, asking, nor done.
    assert_eq!(glyph, None);
    // The row outlasts the card scrolling away, and the same quiet glyph as
    // the card says nothing is asked of the reader.
    assert_eq!(
        runtime.timeline_activity(false, None),
        Some((
            Icon::AgentBackground,
            "1 subagent waiting on background work".into()
        ))
    );
    let child = runtime.snapshot.subagents[0].clone();
    assert_eq!(
        runtime.timeline_activity(false, Some(&child)),
        Some((Icon::AgentBackground, "Waiting on background work".into()))
    );
}

#[test]
fn the_conversations_own_status_reads_ready_only_once_no_subagent_is_at_work() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.ready = true;
    snapshot.finished_at = Some(42);
    snapshot.subagents.push(native_child_fixture());
    assert_eq!(
        runtime.own_conversation_status(),
        (Some(Icon::AgentWorking), "Subagent working".to_owned())
    );
    Arc::make_mut(&mut runtime.snapshot)
        .subagents
        .push(native_child_fixture());
    assert_eq!(runtime.own_conversation_status().1, "Subagents working");
    // Waiting on its own background work: the chat still spins on its tab,
    // so the inspector says what it waits on, with the same quiet glyph.
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.subagents.truncate(1);
    snapshot.subagents[0].status = chat::ToolStatus::Waiting;
    assert_eq!(
        runtime.own_conversation_status(),
        (
            Some(Icon::AgentBackground),
            "Subagent waiting on background work".to_owned()
        )
    );
    // The main conversation's own tab still marks only its own state.
    assert_eq!(runtime.parent_tab_state(), None);
    let mut second = native_child_fixture();
    second.status = chat::ToolStatus::Waiting;
    Arc::make_mut(&mut runtime.snapshot).subagents.push(second);
    assert_eq!(
        runtime.own_conversation_status().1,
        "Subagents waiting on background work"
    );
    // The conversation's own turn outranks its subagents.
    Arc::make_mut(&mut runtime.snapshot).busy = true;
    assert_eq!(
        runtime.own_conversation_status().0,
        Some(Icon::AgentWorking)
    );
    // So does its own failure, which its tab still marks while a subagent's
    // transcript is open, whether the subagents wait or work.
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.busy = false;
    snapshot.detail = "Turn failed".into();
    assert_eq!(
        runtime.own_conversation_status(),
        (Some(Icon::Error), "Failed".to_owned())
    );
    assert_eq!(
        runtime.parent_tab_state(),
        Some((Icon::Error, "Failed".to_owned()))
    );
    Arc::make_mut(&mut runtime.snapshot).subagents[0].status = chat::ToolStatus::Running;
    assert_eq!(
        runtime.own_conversation_status(),
        (Some(Icon::Error), "Failed".to_owned())
    );
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.detail.clear();
    for child in &mut snapshot.subagents {
        child.status = chat::ToolStatus::Succeeded;
    }
    assert_eq!(
        runtime.own_conversation_status(),
        (Some(Icon::Check), "Finished".to_owned())
    );
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.finished_at = None;
    assert_eq!(
        runtime.own_conversation_status(),
        (None, "Ready".to_owned())
    );
}

#[test]
fn a_child_tab_describes_its_reported_model_and_waiting_state() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    Arc::make_mut(&mut runtime.snapshot).selected_model = Some("parent-model".into());
    let mut child = native_child_fixture();
    let describe = |runtime: &Runtime, child: &chat::Subagent| {
        runtime.child_description(child, &runtime.child_label(child, 80))
    };
    let unknown = describe(&runtime, &child);
    // An unreported model is left out, not said to be missing, and every
    // subagent of a Claude chat is Claude's, so that goes unsaid.
    assert!(!unknown.contains("Model"), "{unknown}");
    assert!(!unknown.contains("Claude"), "{unknown}");
    assert!(unknown.contains(" · Task: "), "{unknown}");
    assert!(!unknown.contains("native"), "{unknown}");
    assert!(!unknown.contains("parent-model"));
    child.model = Some("child-model".into());
    child.waiting = true;
    child.detail = "Waiting for your permission".into();
    let known = describe(&runtime, &child);
    assert!(known.contains(" · Model: child-model"), "{known}");
    assert!(known.contains("Waiting for you"));
    assert!(known.contains("Waiting for your permission"));
    // A provider's raw error payload is summarized, not quoted.
    child.detail =
        r#"{"message":"You've hit your limit · resets 1:30pm","type":"rate_limit_error"}"#.into();
    let limited = describe(&runtime, &child);
    assert!(limited.contains("Claude usage limit reached"));
    // Nothing says which day's 1:30pm it was.
    assert!(!limited.contains("1:30pm"));
    assert!(!limited.contains("rate_limit_error"));
    // A finished child's own report is quoted, never read as a failure.
    child.waiting = false;
    child.status = chat::ToolStatus::Succeeded;
    child.detail = "psql gave connection refused until postgres started".into();
    let report = describe(&runtime, &child);
    assert!(report.contains("psql gave connection refused"));
    assert!(!report.contains("connection was interrupted"));
    child.status = chat::ToolStatus::Succeeded;
    assert_eq!(runtime.native_child_status(&child), "Finished");
}

/// A Claude agent stopped by its account's usage limit says so on its own
/// row, while the conversation reads as working, not as waiting for input.
#[test]
fn a_child_on_a_usage_limit_says_so_without_the_conversation_waiting_on_the_reader() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let limit = "Claude: rate_limit\nYou've hit your weekly limit · resets Nov 23, 9am";
    let mut error = said("claude-limit:0", chat::Role::Assistant, limit);
    assert!(chat::failure::mark_provider_error(
        runtime.session.launch.provider,
        &mut error
    ));
    let mut child = native_child_fixture();
    child.detail = limit.into();
    child.items.push(Arc::new(error));
    Arc::make_mut(&mut runtime.snapshot)
        .subagents
        .push(child.clone());
    // Its reset is part of them only while it is still to come.
    let summary = runtime.child_failure_words(&child, limit);
    assert!(summary.contains("weekly limit reached"), "{summary}");
    assert_eq!(
        runtime.timeline_activity(false, Some(&child)),
        Some((Icon::UsageLimit, summary.clone()))
    );
    assert!(
        runtime
            .child_description(&child, &runtime.child_label(&child, 80))
            .contains(&summary)
    );
    assert_eq!(
        runtime.snapshot.activity(),
        crate::agent::ActivityState::Working
    );
    let (glyph, label) = runtime.conversation_status(false);
    assert_eq!(glyph, Some(Icon::AgentWorking), "{label}");
    assert!(!label.contains("waiting"), "{label}");
}

#[test]
fn cold_child_find_acceptance_changes_retained_revision_without_another_query_edit() {
    use iced::advanced::{layout, widget::Tree};
    use iced::futures::StreamExt;
    let item = |id: &str, text: String| Arc::new(said(id, chat::Role::Assistant, text));
    let (runtime, handle) = frame_cost::live_runtime(&[]);
    let target = runtime.target;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.subagents = vec![chat::Subagent {
        items: vec![
            item("short", "child needle".into()),
            Arc::new(chat::Item {
                id: "other".into(),
                role: chat::Role::Assistant,
                content: ItemContent::Tool {
                    name: "Read".into(),
                    input: "{}".into(),
                    output: format!("{}needle", "unrelated\n".repeat(5000)),
                    status: chat::ToolStatus::Succeeded,
                },
                at: None,
                started_at: None,
            }),
        ],
        ..native_child_fixture()
    }];
    handle.publish_snapshot_for_test(snapshot);
    app.chat_runtime_mut(target).unwrap().refresh();
    drop(app.handle_chat_ui(Action::SelectSubagent(target, Some("native-child".into()))));
    let mut task = app.handle_chat_ui(Action::Find(target, "needle".into()));
    // The admitted raw snapshot predates reader preparation. Its first
    // accepted Pattern cannot authorize uncapping a later ready reader.
    preparation::drain_fixture(app.chat_runtime_mut(target).unwrap());
    let before = app
        .chat_runtime_mut(target)
        .unwrap()
        .child_find_revision()
        .unwrap();
    assert_eq!(
        before.1, 0,
        "raw worker has not published the shared Pattern"
    );
    let renderer = crate::app::tests::headless_renderer();
    let mut tree = Tree::empty();
    let render = |app: &mut Cagents, tree: &mut Tree| {
        let runtime = app.chat_runtime_mut(target).unwrap();
        let mut element = view_at(runtime, 600.0);
        tree.diff(&mut element);
        element.as_widget_mut().layout(
            tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, 800.0)),
        );
    };
    render(&mut app, &mut tree);
    let built = virtualized::constructed_rows();
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for _ in 0..8 {
        let next = executor.block_on(async {
            let mut stream =
                iced::runtime::task::into_stream(task).expect("real pending raw Find task");
            tokio::time::timeout(Duration::from_secs(10), async {
                while let Some(effect) = stream.next().await {
                    if let iced::runtime::Action::Output(cosmic::Action::App(Message::ChatUi(
                        action @ (Action::FindGroups(..)
                        | Action::FindResume(..)
                        | Action::FindAvailable),
                    ))) = effect
                    {
                        return action;
                    }
                }
                panic!("raw Find completion");
            })
            .await
            .unwrap()
        });
        task = app.handle_chat_ui(next);
        if find_navigation::render_revision(target) != 0 {
            break;
        }
    }
    drop(task);
    let after = app
        .chat_runtime_mut(target)
        .unwrap()
        .child_find_revision()
        .unwrap();
    assert_eq!(
        before.0, after.0,
        "completion must not invent another user query edit"
    );
    assert_ne!(
        before, after,
        "accepted Pattern invalidates retained short native child rows"
    );
    assert!(after.1 != 0);
    render(&mut app, &mut tree);
    assert!(
        virtualized::constructed_rows() > built,
        "the existing native Tree rebuilds the changed child row"
    );
    // The first accepted raw snapshot names a closed step. Explicit
    // disclosure creates its actual reader before the next raw scan;
    // laying out the closed row alone does not prepare ToolText.
    assert!(
        app.chat_runtime_mut(target).unwrap().child_cache["other"]
            .tool_output
            .is_none(),
        "the initial raw plan predates actual reader readiness"
    );
    drop(app.handle_chat_ui(Action::Toggle(target, "other".into())));
    preparation::drain_fixture(app.chat_runtime_mut(target).unwrap());
    assert!(app.chat_runtime_mut(target).unwrap().item_expanded("other"));
    render(&mut app, &mut tree);
    let (reader, text, cache_revision) = {
        let cached = &app.chat_runtime_mut(target).unwrap().child_cache["other"];
        let output = cached.tool_output.as_ref().unwrap();
        (output.find_identity(), output.text.clone(), cached.revision)
    };
    assert!(!find_navigation::tool_uncapped(target, reader, &text));
    // A real manual navigation cancellation leaves the current query and
    // accepted stable groups intact, allowing the coalesced raw refresh.
    app.chat_runtime_mut(target)
        .unwrap()
        .find_navigation
        .cancel();
    let task = app.resume_current_find(target, false);
    let raw_reply = |task| {
        executor.block_on(async {
            let mut stream = iced::runtime::task::into_stream(task)
                .expect("same-query current-reader raw worker");
            tokio::time::timeout(Duration::from_secs(10), async {
                while let Some(effect) = stream.next().await {
                    if let iced::runtime::Action::Output(cosmic::Action::App(Message::ChatUi(
                        action @ Action::FindGroups(..),
                    ))) = effect
                    {
                        return action;
                    }
                }
                panic!("second actual raw worker completion");
            })
            .await
            .unwrap()
        })
    };
    drop(app.handle_chat_ui(raw_reply(task)));
    let current = app.chat_runtime_mut(target).unwrap();
    let reader_phase = current.child_find_revision().unwrap();
    assert_eq!(
        reader_phase.0, after.0,
        "reader readiness does not edit the query"
    );
    assert_ne!(
        reader_phase.1, after.1,
        "new exact uncapping bindings advance the accepted render phase"
    );
    assert_eq!(
        current.child_cache["other"].revision, cache_revision,
        "only accepted reader bindings changed"
    );
    assert!(find_navigation::tool_uncapped(target, reader, &text));
    let built = virtualized::constructed_rows();
    render(&mut app, &mut tree);
    assert!(
        virtualized::constructed_rows() > built,
        "the same retained native Tree rebuilds for the second accepted reader plan"
    );
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.subagents[0]
        .items
        .push(item("tail", "fresh unrelated tail".into()));
    handle.publish_snapshot_for_test(snapshot);
    app.chat_runtime_mut(target).unwrap().refresh();
    app.chat_runtime_mut(target)
        .unwrap()
        .find_navigation
        .cancel();
    let task = app.resume_current_find(target, false);
    drop(app.handle_chat_ui(raw_reply(task)));
    assert_eq!(
        find_navigation::render_revision(target),
        reader_phase.1,
        "an actual new raw result for unrelated tail append reuses unchanged exact reader bindings"
    );
}

#[test]
fn selected_child_find_navigation_resolves_real_scoped_widget_anchors() {
    use iced::advanced::{
        Layout,
        widget::{Operation, operation::Outcome},
    };
    use iced::futures::StreamExt;
    let item = |id: &str, text: &str| said(id, chat::Role::Assistant, text);
    let (runtime, handle) = frame_cost::live_runtime(&[item("bc", "parent needle")]);
    let target = runtime.target;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.subagents = [("a", "bc"), ("ab", "c")]
        .into_iter()
        .map(|(child, id)| chat::Subagent {
            id: child.into(),
            // Long messages on both sides keep it off the screen, so Find scrolls.
            items: (0..12)
                .map(|index| {
                    if index == 6 {
                        item(id, "child needle")
                    } else {
                        item(&format!("other-{index}"), &"Other words. ".repeat(80))
                    }
                })
                .map(Arc::new)
                .collect(),
            ..native_child_fixture()
        })
        .collect();
    handle.publish_snapshot_for_test(snapshot);
    app.chat_runtime_mut(target).unwrap().refresh();
    let renderer = crate::app::tests::headless_renderer();
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut previous_anchor = None;
    for (child, item, framed) in [("a", "bc", "1:abc"), ("ab", "c", "2:abc")] {
        drop(app.handle_chat_ui(Action::SelectSubagent(target, Some(child.into()))));
        preparation::drain_fixture(app.chat_runtime_mut(target).unwrap());
        let task = find_navigation::find_for_test(&mut app, target, "needle".into());
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert_eq!(runtime.find_matches.iter().collect::<Vec<_>>(), vec![item]);
        let expected =
            iced::advanced::widget::Id::new(format!("chat-child-item-{}-{framed}", target.card));
        assert_ne!(
            previous_anchor.as_ref(),
            Some(&expected),
            "opaque child/item boundaries must be unambiguous"
        );
        previous_anchor = Some(expected.clone());
        let mut element = view_at(runtime, 600.0);
        let (mut tree, node) = laid_out(&mut element, &renderer, iced::Size::new(600.0, 800.0));
        struct Anchors {
            expected: iced::advanced::widget::Id,
            count: usize,
        }
        impl Operation for Anchors {
            fn custom(
                &mut self,
                _: Option<&widget::Id>,
                _: iced::Rectangle,
                state: &mut dyn std::any::Any,
            ) {
                if let Some(policy) = state.downcast_mut::<virtualized::PlaceholderPolicy>() {
                    policy.visit = false;
                    policy.wanted = Some(self.expected.clone());
                }
            }
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn container(&mut self, id: Option<&iced::advanced::widget::Id>, _: iced::Rectangle) {
                self.count += usize::from(id == Some(&self.expected));
            }
        }
        let anchors = operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            Anchors { expected, count: 0 },
        );
        assert_eq!(
            anchors.count, 1,
            "the selected child's row owns its Find anchor"
        );
        executor.block_on(async {
            let mut stream = iced::runtime::task::into_stream(task)
                .expect("Find must navigate a visible child match");
            let Some(iced::runtime::Action::Widget(mut operation)) =
                tokio::time::timeout(Duration::from_millis(250), stream.next())
                    .await
                    .unwrap()
            else {
                panic!("Find must produce its scroll widget operation");
            };
            element.as_widget_mut().operate(
                &mut tree,
                Layout::new(&node),
                &renderer,
                operation.as_mut(),
            );
            assert!(
                matches!(operation.finish(), Outcome::Chain(_)),
                "Find navigation must resolve the selected child row, not an absent parent turn"
            );
        });
    }
    executor.shutdown_background();
}

#[test]
fn actual_find_actions_mount_deep_logical_matches_and_reject_late_navigation() {
    drive_deep_find(false);
}
#[test]
fn actual_find_current_target_appends_keep_pending_geometry_through_parser_publications() {
    drive_deep_find(true);
}
#[test]
fn actual_find_navigation_keeps_its_thirty_second_expiry() {
    use iced::futures::{FutureExt, StreamExt};
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    let (runtime, _handle) = frame_cost::live_runtime(&[]);
    let target = runtime.target;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    let mut stream = iced::runtime::task::into_stream(app.begin_find_navigation(
        target,
        "answer".into(),
        "answer".into(),
    ))
    .expect("navigation owns its production deadline");
    executor.block_on(async {
        // Iced tasks yield before polling their futures. Receiving the
        // actual resume proves both batched timers have started.
        let started = tokio::time::Instant::now();
        while !matches!(
            stream.next().await.expect("navigation resumes"),
            iced::runtime::Action::Output(cosmic::Action::App(Message::ChatUi(
                Action::FindResume(..)
            )))
        ) {}
        tokio::time::advance(started + Duration::from_secs(29) - tokio::time::Instant::now()).await;
        assert!(stream.next().now_or_never().is_none());
        assert!(
            app.chat_runtime_mut(target)
                .unwrap()
                .find_navigation
                .pending()
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        let Some(iced::runtime::Action::Output(cosmic::Action::App(
            message @ Message::ChatUi(Action::FindExpired(..)),
        ))) = stream.next().await
        else {
            panic!("the production deadline must expire navigation at thirty seconds");
        };
        assert_eq!(
            tokio::time::Instant::now(),
            started + Duration::from_secs(30)
        );
        drop(app.update(message));
        assert!(
            !app.chat_runtime_mut(target)
                .unwrap()
                .find_navigation
                .pending()
        );
    });
    executor.shutdown_background();
}

fn drive_deep_find(append_target: bool) {
    use iced::advanced::{
        Layout, Shell, layout, mouse,
        widget::{Operation, Tree, operation},
    };
    use iced::futures::{FutureExt, StreamExt, stream::BoxStream};
    type Effect = iced::runtime::Action<cosmic::Action<Message>>;
    struct Visible {
        identity: u64,
        byte: usize,
        translation: iced::Vector,
        pending: Option<(iced::Vector, iced::Rectangle)>,
        clips: Vec<iced::Rectangle>,
        found: bool,
        sample: Option<(iced::Rectangle, Vec<iced::Rectangle>)>,
    }
    impl Operation for Visible {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            let old = self.translation;
            let pushed = if let Some((translation, viewport)) = self.pending.take() {
                let viewport = iced::Rectangle {
                    x: viewport.x - self.translation.x,
                    y: viewport.y - self.translation.y,
                    ..viewport
                };
                self.clips.push(viewport);
                self.translation += translation;
                true
            } else {
                false
            };
            visit(self);
            if pushed {
                self.clips.pop();
            }
            self.translation = old;
        }
        fn scrollable(
            &mut self,
            _: Option<&widget::Id>,
            viewport: iced::Rectangle,
            _: iced::Rectangle,
            translation: iced::Vector,
            _: &mut dyn operation::Scrollable,
        ) {
            self.pending = Some((translation, viewport));
        }
        fn custom(
            &mut self,
            _: Option<&widget::Id>,
            bounds: iced::Rectangle,
            state: &mut dyn std::any::Any,
        ) {
            if let Some(prose) = state.downcast_ref::<selectable_prose::State>()
                && let Some(local) = prose.logical_byte_bounds(self.identity, self.byte)
            {
                let glyph = iced::Rectangle {
                    x: bounds.x + local.x - self.translation.x,
                    y: bounds.y + local.y - self.translation.y,
                    ..local
                };
                self.sample = Some((glyph, self.clips.clone()));
                self.found |= !self.clips.is_empty()
                    && self
                        .clips
                        .iter()
                        .all(|clip| glyph.intersection(clip).is_some());
            }
        }
    }
    fn view<'a>(
        runtime: &'a Runtime,
        shortcuts: &'a crate::settings::KeyboardShortcuts,
    ) -> Element<'a, Message> {
        view_with(runtime, shortcuts, 600.0)
    }
    fn push(streams: &mut Vec<BoxStream<'static, Effect>>, task: Task<Message>) {
        if let Some(stream) = iced::runtime::task::into_stream(task) {
            streams.push(stream.boxed());
        }
    }
    let renderer = crate::app::tests::headless_renderer();
    // This fixture holds geometry through 24 real parser publications; use
    // simulated frame time for its functional navigation deadline.
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(append_target)
        .build()
        .unwrap();
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let needle = "FW16_UNIQUE_DEEP_NEEDLE";
    let paragraph = format!("{} {needle}", "wide prose café λ ".repeat(16_000));
    let code = format!(
        "```text\n{}{} {needle}\n```",
        "bounded line\n".repeat(2_000),
        "W".repeat(8_000)
    );
    let nested = format!(
        "{}> {needle}",
        (0..300)
            .map(|index| format!("> Nested paragraph {index}\n>\n"))
            .collect::<String>()
    );
    let output = format!(
        "{}{} {needle}",
        "tool line\n".repeat(2_000),
        "Z".repeat(8_000)
    );
    for (child, content, path, byte) in [
        (
            false,
            ItemContent::Text {
                text: paragraph.clone(),
                thinking: false,
                phase: chat::Phase::Final,
            },
            vec![0, 0],
            paragraph.find(needle).unwrap(),
        ),
        (
            true,
            ItemContent::Text {
                text: code.clone(),
                thinking: false,
                phase: chat::Phase::Final,
            },
            vec![0, 0],
            code.find(needle).unwrap() - "```text\n".len(),
        ),
        (
            false,
            ItemContent::Text {
                text: nested,
                thinking: false,
                phase: chat::Phase::Final,
            },
            vec![0, 0, 300],
            0,
        ),
        (
            false,
            ItemContent::Tool {
                name: "FixtureInspect".into(),
                input: "fixture".into(),
                output: output.clone(),
                status: chat::ToolStatus::Succeeded,
            },
            vec![5],
            output.find(needle).unwrap(),
        ),
    ]
    .into_iter()
    .take(if append_target { 1 } else { 4 })
    {
        let item = chat::Item {
            id: "deep-answer".into(),
            role: chat::Role::Assistant,
            content,
            at: None,
            started_at: None,
        };
        let (runtime, handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
        let target = runtime.target;
        let mut app = crate::app::tests::context_inspector_test_app(false);
        // Native navigation mutations require an authoritative open card,
        // in addition to its live runtime. Exercise that admission guard.
        let mut card = crate::app::tests::terminal_card_state();
        card.id = target.card;
        card.generation = target.generation;
        card.kind = CardKind::Chat(runtime.session.clone());
        let durable = Arc::make_mut(&mut app.durable);
        durable.cards.push(card);
        durable.focused = Some(target.card);
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        app.cards
            .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
        if child {
            let mut snapshot = (*handle.snapshot()).clone();
            snapshot.generation += 1;
            snapshot.subagents = vec![chat::Subagent {
                id: "deep-child".into(),
                items: vec![Arc::new(item.clone())],
                ..native_child_fixture()
            }];
            handle.publish_snapshot_for_test(snapshot);
            app.chat_runtime_mut(target).unwrap().refresh();
            drop(app.handle_chat_ui(Action::SelectSubagent(target, Some("deep-child".into()))));
            preparation::drain_fixture(app.chat_runtime_mut(target).unwrap());
        }
        let delayed = !append_target && !child && path == [0, 0];
        if append_target {
            let mut snapshot = (*handle.snapshot()).clone();
            snapshot.generation += 1;
            snapshot.busy = true;
            snapshot.items[0] = Arc::new(item.clone());
            handle.publish_snapshot_for_test(snapshot);
            app.chat_runtime_mut(target).unwrap().refresh();
            preparation::drain_fixture(app.chat_runtime_mut(target).unwrap());
        }
        let mut streams = Vec::new();
        let mut availability = Box::pin(iced::futures::stream::select(
            flow_layout::availability_stream(),
            find_navigation::availability_stream(),
        ));
        push(
            &mut streams,
            app.handle_chat_ui(Action::Find(target, needle.into())),
        );
        let identity = selection::logical_identity(&item.id, &path);
        // Stall the actual worker boundary for the single large paragraph.
        // Dropping the sender on panic releases the reclaimer immediately.
        let mut release = delayed.then(preparation::hold_retirement);
        let stale_request = delayed.then(|| {
            let cache = flow_layout::Cache::default();
            let entry = cache.entry(
                u64::MAX,
                vec![iced::widget::text::Span::new("old leaf".to_owned())].into(),
            );
            let mut state = entry.borrow_mut();
            state.bind_target(target);
            state.configure(600.0, iced::Pixels(14.0), iced::Font::default());
            state
                .request()
                .expect("real request from an evicted unrelated leaf")
        });
        let mut stalled_locations = 0;
        let mut navigated = false;
        let mut tree = Tree::empty();
        let viewport = iced::Rectangle::with_size(iced::Size::new(600.0, 500.0));
        let limits = layout::Limits::new(iced::Size::ZERO, viewport.size());
        let deadline =
            executor.block_on(async { tokio::time::Instant::now() }) + Duration::from_secs(30);
        let mut seen = false;
        let mut passes = 0;
        let mut last_geometry = None;
        let mut locations = std::collections::VecDeque::new();
        let mut preparation_jobs = HashSet::new();
        let mut buffered_reply = None;
        let mut target_publications = 0;
        let mut accepted_publications = 0;
        while executor.block_on(async { tokio::time::Instant::now() }) < deadline {
            passes += 1;
            // Materialize the actual admitted parser subscriptions once per
            // recipe, including their real spawn_blocking worker/results, and
            // the one that tells of those results.
            let preparation = &app.chat_runtime_mut(target).unwrap().preparation;
            for subscription in preparation
                .subscriptions(target)
                .into_iter()
                .chain(preparation.arrivals(target))
            {
                for recipe in iced::advanced::subscription::into_recipes(subscription) {
                    let mut hash = iced::advanced::subscription::Hasher::default();
                    recipe.hash(&mut hash);
                    if preparation_jobs.insert(std::hash::Hasher::finish(&hash)) {
                        streams.push(
                            recipe
                                .stream(iced::futures::stream::empty().boxed())
                                .map(|message| {
                                    iced::runtime::Action::Output(cosmic::Action::App(message))
                                })
                                .boxed(),
                        );
                    }
                }
            }
            let mut effects = Vec::new();
            executor.block_on(async {
                let mut index = 0;
                while index < streams.len() {
                    let mut finished = false;
                    for _ in 0..8 {
                        match tokio::time::timeout(Duration::from_millis(1), streams[index].next())
                            .await
                        {
                            Ok(Some(effect)) => effects.push(effect),
                            Ok(None) => {
                                finished = true;
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                    if finished {
                        drop(streams.remove(index));
                    } else {
                        index += 1;
                    }
                }
                // Drive the same coalesced current-state/change stream as
                // the native subscription, after actual permit release.
                while let Some(Some(message)) = availability.next().now_or_never() {
                    effects.push(iced::runtime::Action::Output(cosmic::Action::App(message)));
                }
                // A native redraw is paced by the event loop. Keep this
                // fixture from exhausting a synthetic iteration cap while
                // real full-context shaping is still running off-thread.
                tokio::time::sleep(Duration::from_millis(16)).await;
            });
            let runtime = app.chat_runtime_mut(target).unwrap();
            let mut element = view(runtime, &shortcuts);
            // Match the native runtime: initialize/reconcile the root tag
            // and state before diffing its children or delivering events.
            tree.diff(element.as_widget_mut());
            let mut node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            let mut messages = Vec::new();
            for effect in effects {
                match effect {
                    iced::runtime::Action::Widget(operation) => {
                        let mut current = Some(operation);
                        while let Some(mut operation) = current.take() {
                            element.as_widget_mut().operate(
                                &mut tree,
                                Layout::new(&node),
                                &renderer,
                                operation.as_mut(),
                            );
                            if let operation::Outcome::Chain(next) = operation.finish() {
                                current = Some(next);
                            }
                        }
                        node = element
                            .as_widget_mut()
                            .layout(&mut tree, &renderer, &limits);
                    }
                    iced::runtime::Action::Output(cosmic::Action::App(message)) => {
                        messages.push(message)
                    }
                    _ => {}
                }
            }
            element.as_widget_mut().update(
                &mut tree,
                &iced::Event::Window(iced::window::Event::RedrawRequested(
                    iced::time::Instant::now(),
                )),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut iced::advanced::clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            let visible = operated(
                &mut element,
                &mut tree,
                &node,
                &renderer,
                Visible {
                    identity,
                    byte,
                    translation: iced::Vector::ZERO,
                    pending: None,
                    clips: Vec::new(),
                    found: false,
                    sample: None,
                },
            );
            let pending = runtime.find_navigation.pending();
            navigated |= pending;
            if visible.sample.is_some() {
                last_geometry = visible.sample;
            }
            drop(element);
            for message in messages {
                if append_target
                    && target_publications == 0
                    && buffered_reply.is_none()
                    && matches!(&message, Message::ChatUi(Action::FlowReady(_, _, Some(_))))
                {
                    // Hold an actual produced reply, including its source
                    // and output admission, without blocking parser workers.
                    buffered_reply = Some(message);
                    continue;
                }
                if let Message::ChatUi(Action::FindLocated(_, _, _, location)) = &message {
                    if release.is_some()
                        && location
                            .as_ref()
                            .is_some_and(|location| location.shape_pending.is_some())
                    {
                        stalled_locations += 1;
                    }
                    if locations.len() == 16 {
                        locations.pop_front();
                    }
                    locations.push_back(location.clone());
                }
                push(&mut streams, app.update(message));
            }
            if release.is_some() {
                let corrections = app
                    .chat_runtime_mut(target)
                    .unwrap()
                    .find_navigation
                    .correction_count();
                navigated |= corrections.is_some();
                assert!(
                    !navigated || corrections.is_some_and(|count| count < 16),
                    "delayed current geometry keeps Find pending without spending its correction budget"
                );
                if stalled_locations >= 24 {
                    release.take().unwrap().send(()).unwrap();
                } else {
                    // This exact stale same-card completion is rejected by
                    // source ownership, but still delivers the real handler's
                    // geometry wake. It cannot burn the current Find budget.
                    push(
                        &mut streams,
                        app.handle_chat_ui(Action::FlowReady(
                            target,
                            stale_request.as_ref().unwrap().clone(),
                            None,
                        )),
                    );
                }
            }
            if buffered_reply.is_some() {
                let runtime = app.chat_runtime_mut(target).unwrap();
                assert!(
                    runtime
                        .find_navigation
                        .correction_count()
                        .is_some_and(|count| count < 16),
                    "current target publications preserve the pending Find correction budget"
                );
                let current = runtime.active_item(&item.id).unwrap().clone();
                let accepted = runtime.cache.get(&item.id).is_some_and(|cached| {
                    !cached.placeholder
                        && cached
                            .item
                            .as_ref()
                            .is_some_and(|shown| Arc::ptr_eq(shown, &current))
                });
                if accepted
                    && runtime.find_navigation.current_hit()
                        == Some((item.id.as_str(), identity, byte))
                {
                    let (catalog, _) = runtime.selection_document();
                    let actual = catalog
                        .owned_search_blocks(&HashSet::from([item.id.clone()]))
                        .into_iter()
                        .find(|(_, _, text)| text.contains(needle))
                        .unwrap();
                    assert_eq!((actual.1, actual.2.find(needle)), (identity, Some(byte)));
                    accepted_publications = target_publications;
                    if target_publications == 24 {
                        assert!(
                            actual.2.ends_with(" verified append 24"),
                            "the exact current accepted catalog contains the final source publication"
                        );
                        push(&mut streams, app.update(buffered_reply.take().unwrap()));
                    } else {
                        target_publications += 1;
                        use chat::presentation::{ItemChange, Presentation};
                        let previous = handle.snapshot();
                        let old = previous
                            .items
                            .iter()
                            .find(|source| source.id == item.id)
                            .unwrap();
                        let mut next = (**old).clone();
                        let ItemContent::Text { text, .. } = &mut next.content else {
                            unreachable!();
                        };
                        text.push_str(&format!(" verified append {target_publications}"));
                        let change = ItemChange::between(Some(old), &next);
                        assert!(
                            matches!(change, ItemChange::Append { .. }),
                            "the real presentation validator receives an append delta"
                        );
                        let mut metadata = (*previous).clone();
                        metadata.generation += 1;
                        metadata.items.clear();
                        handle.publish_presentation_for_test(Presentation {
                            base_generation: previous.generation,
                            file_changes_unchanged: false,
                            metadata,
                            order: vec![item.id.clone()],
                            changes: vec![change],
                            children: vec![],
                        });
                        let next = handle.snapshot().items[0].clone();
                        assert!(
                            handle.known_append(old, &next),
                            "actual client lineage authenticates each current-target publication"
                        );
                        push(
                            &mut streams,
                            app.handle_chat_ui(Action::Wake(target, Wake::Changed)),
                        );
                    }
                }
            }
            if append_target {
                // All UI borrows have ended. Acknowledge retired output
                // admission before the next paused-clock tick across this
                // handoff to the process-owned std reclaimer.
                preparation::retirement_barrier();
            }
            if navigated
                && !pending
                && visible.found
                && (!append_target || accepted_publications == 24)
            {
                seen = true;
                break;
            }
        }
        assert!(
            !append_target
                || (target_publications == 24
                    && accepted_publications == 24
                    && buffered_reply.is_none()),
            "more than sixteen real target appends were accepted and reindexed before releasing Flow"
        );
        assert!(
            !delayed || stalled_locations >= 24,
            "actual current geometry survived more than sixteen unrelated completion wakes"
        );
        assert!(
            seen,
            "actual Find action must expose the deep mounted glyph; child={child}, path={path:?}, byte={byte}, passes={passes}, streams={}, navigation={}, last_geometry={last_geometry:?}, locations={locations:?}",
            streams.len(),
            app.chat_runtime_mut(target)
                .unwrap()
                .find_navigation
                .diagnostic(),
        );
        // A collapsed tool exposes its output only after the real accepted
        // Find plan expands it. Verify the same source oracle after that
        // user path and actual mounted glyph, without pre-expanding it.
        let (catalog, _) = app.chat_runtime_mut(target).unwrap().selection_document();
        let actual = catalog
            .owned_search_blocks(&HashSet::from([item.id.clone()]))
            .into_iter()
            .find(|(_, _, text)| text.contains(needle))
            .expect("actual prepared source catalog includes the deep needle");
        assert_eq!(actual.1, identity, "fixture logical path {path:?}");
        assert_eq!(actual.2.find(needle), Some(byte), "fixture logical byte");
        assert_eq!(
            app.chat_runtime_mut(target).unwrap().find_matches.len(),
            1,
            "main matching-group count is preserved"
        );
        for forward in [true, false] {
            // The single match wraps in both directions through the real
            // action and creates a fresh guarded navigation intent.
            drop(app.handle_chat_ui(Action::FindNext(target, forward)));
            let runtime = app.chat_runtime_mut(target).unwrap();
            assert_eq!(runtime.find_index, 0);
            let intent = runtime.find_navigation.guard();
            assert!(intent.current());
            drop(app.handle_chat_ui(Action::Scrolled(
                target,
                child.then(|| "deep-child".into()),
                Scroll::new(0.0, 10_000.0, 500.0),
                Some(Page::Earlier),
            )));
            assert!(
                !intent.current(),
                "a late queued correction cannot override actual user navigation"
            );
            assert!(
                !app.chat_runtime_mut(target)
                    .unwrap()
                    .find_navigation
                    .pending()
            );
        }
    }
    executor.shutdown_background();
}

#[test]
fn find_reveals_long_prompts_and_restores_disclosures_in_each_transcript() {
    use iced::advanced::layout;
    let prompt = |suffix: &str| {
        said(
            "same#opaque-id",
            chat::Role::User,
            format!("{}{suffix}", "A long prompt line.\n".repeat(128)),
        )
    };
    let (runtime, handle) = frame_cost::live_runtime(&[prompt("parent-only-suffix")]);
    let target = runtime.target;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.subagents = vec![chat::Subagent {
        items: vec![Arc::new(prompt("child-only-suffix"))],
        ..native_child_fixture()
    }];
    handle.publish_snapshot_for_test(snapshot);
    app.chat_runtime_mut(target).unwrap().refresh();
    let renderer = crate::app::tests::headless_renderer();
    let rendered = |runtime: &mut Runtime| {
        // A newly selected child has its own actual parser preparation;
        // completing Flow cannot manufacture a missing prompt DTO.
        preparation::drain_fixture(runtime);
        let mut element = runtime.prompt_view(runtime.active_item("same#opaque-id").unwrap());
        let (mut tree, _) = laid_out(&mut element, &renderer, iced::Size::new(600.0, 8000.0));
        for cached in runtime.cache.values().chain(runtime.child_cache.values()) {
            cached.flow_cache.complete_fixture();
        }
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, 8000.0)),
        );
        let text = operated(&mut element, &mut tree, &node, &renderer, Prose::default());
        text.0.join("\n")
    };
    assert!(!rendered(app.chat_runtime_mut(target).unwrap()).contains("parent-only-suffix"));
    drop(find_navigation::find_for_test(
        &mut app,
        target,
        "parent-only-suffix".into(),
    ));
    assert!(
        rendered(app.chat_runtime_mut(target).unwrap()).contains("parent-only-suffix"),
        "a parent prompt Find match must be visible beyond its collapsed cutoff"
    );
    drop(find_navigation::find_for_test(
        &mut app,
        target,
        "absent".into(),
    ));
    assert!(!rendered(app.chat_runtime_mut(target).unwrap()).contains("parent-only-suffix"));
    drop(find_navigation::find_for_test(
        &mut app,
        target,
        "parent-only-suffix".into(),
    ));
    drop(app.handle_chat_ui(Action::CloseFind(target)));
    assert!(!rendered(app.chat_runtime_mut(target).unwrap()).contains("parent-only-suffix"));
    drop(app.handle_chat_ui(Action::SelectSubagent(target, Some("native-child".into()))));
    assert!(!rendered(app.chat_runtime_mut(target).unwrap()).contains("child-only-suffix"));
    drop(find_navigation::find_for_test(
        &mut app,
        target,
        "child-only-suffix".into(),
    ));
    assert!(
        rendered(app.chat_runtime_mut(target).unwrap()).contains("child-only-suffix"),
        "a child prompt Find match must be visible beyond its collapsed cutoff"
    );
    assert!(
        !app.chat_runtime_mut(target)
            .unwrap()
            .expanded
            .contains("same#opaque-id")
    );
    drop(find_navigation::find_for_test(
        &mut app,
        target,
        "absent".into(),
    ));
    assert!(!rendered(app.chat_runtime_mut(target).unwrap()).contains("child-only-suffix"));
    drop(find_navigation::find_for_test(
        &mut app,
        target,
        "child-only-suffix".into(),
    ));
    drop(app.handle_chat_ui(Action::CloseFind(target)));
    assert!(!rendered(app.chat_runtime_mut(target).unwrap()).contains("child-only-suffix"));
    drop(find_navigation::find_for_test(
        &mut app,
        target,
        "child-only-suffix".into(),
    ));
    drop(app.handle_chat_ui(Action::Toggle(target, "same#opaque-id".into())));
    drop(app.handle_chat_ui(Action::Toggle(target, "same#opaque-id".into())));
    drop(app.handle_chat_ui(Action::SelectSubagent(target, None)));
    assert!(!rendered(app.chat_runtime_mut(target).unwrap()).contains("parent-only-suffix"));
    drop(app.handle_chat_ui(Action::CloseFind(target)));
    drop(app.handle_chat_ui(Action::SelectSubagent(target, Some("native-child".into()))));
    assert!(
        rendered(app.chat_runtime_mut(target).unwrap()).contains("child-only-suffix"),
        "explicit child expansion survives search close and transcript switches"
    );
    drop(app.handle_chat_ui(Action::SelectSubagent(target, None)));
    drop(find_navigation::find_for_test(
        &mut app,
        target,
        "parent-only-suffix".into(),
    ));
    drop(app.handle_chat_ui(Action::Toggle(target, "same#opaque-id".into())));
    drop(app.handle_chat_ui(Action::Toggle(target, "same#opaque-id".into())));
    drop(app.handle_chat_ui(Action::CloseFind(target)));
    assert!(
        rendered(app.chat_runtime_mut(target).unwrap()).contains("parent-only-suffix"),
        "explicit parent prompt choice survives Find closure too"
    );
    drop(app.handle_chat_ui(Action::SelectSubagent(target, Some("native-child".into()))));
    assert!(rendered(app.chat_runtime_mut(target).unwrap()).contains("child-only-suffix"));
}

/// A subagent's transcript is headed by whose it is, named in full for
/// assistive technology, and by the way back to the conversation.
#[test]
fn selected_native_child_renders_identity_and_way_back() {
    use iced::advanced::Layout;
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let mut child = native_child_fixture();
    child.model = Some("child-model".into());
    child.waiting = true;
    child.detail = "Waiting for your permission".into();
    runtime.selected_subagent = Some(child.id.clone());
    Arc::make_mut(&mut runtime.snapshot).subagents.push(child);
    let mut element = view_at(&runtime, 600.0);
    let renderer = crate::app::tests::headless_renderer();
    let (tree, node) = laid_out(&mut element, &renderer, iced::Size::new(600.0, 800.0));
    let accessible =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, iced::mouse::Cursor::Unavailable);
    let labels: Vec<_> = a11y_nodes(&accessible)
        .filter_map(|node| node.node().label().map(str::to_owned))
        .collect();
    assert!(
        labels
            .iter()
            .any(|label| label.contains("Model: child-model") && label.contains("Waiting for you")),
        "{labels:?}"
    );
    assert!(
        labels
            .iter()
            .any(|label| label.starts_with("Scout · Waiting · ")
                && label.contains("Task: Inspect repository")),
        "{labels:?}"
    );
    assert!(
        labels
            .iter()
            .any(|label| label.starts_with("Back to the chat")),
        "{labels:?}"
    );
}

/// Marks the end of the newest source in the native reader tests.
const LATEST_END: &str = "LATEST_END_NATIVE_ATTESTATION";

/// The transcript scroller as one native read finds it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Reading {
    pub(super) top: f32,
    pub(super) travel: f32,
    pub(super) viewport: iced::Rectangle,
    /// Whether the transcript's selectable prose holds [`LATEST_END`].
    latest_end: bool,
}

/// Reads the scroller `id`, then scrolls it to `bottom` when one is given.
struct ReaderProbe {
    id: widget::Id,
    bottom: Option<f32>,
    reading: Option<Reading>,
    latest_end: bool,
}

impl iced::advanced::widget::Operation for ReaderProbe {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation)) {
        visit(self);
    }
    fn custom(
        &mut self,
        _: Option<&widget::Id>,
        _: iced::Rectangle,
        state: &mut dyn std::any::Any,
    ) {
        if let Some(prose) = state.downcast_ref::<selectable_prose::State>() {
            self.latest_end |= prose.plain.contains(LATEST_END);
        }
    }
    fn scrollable(
        &mut self,
        id: Option<&widget::Id>,
        viewport: iced::Rectangle,
        content: iced::Rectangle,
        translation: iced::Vector,
        state: &mut dyn iced::advanced::widget::operation::Scrollable,
    ) {
        if id == Some(&self.id) {
            self.reading = Some(Reading {
                top: translation.y,
                travel: (content.height - viewport.height).max(0.0),
                viewport,
                latest_end: false,
            });
            if let Some(bottom) = self.bottom.take() {
                state.scroll_to(iced::widget::scrollable::AbsoluteOffset {
                    x: None,
                    y: Some(bottom),
                });
            }
        }
    }
}

/// An 80-section answer, `cold-rich`, long enough to scroll well past 500.
fn cold_rich() -> chat::Item {
    let source = (0..80)
        .map(|index| {
            format!(
                "## Section {index:04}\n\nReading paragraph {index:04}: {}\n\n",
                "ordinary text ".repeat(12)
            )
        })
        .collect::<String>();
    said("cold-rich", chat::Role::Assistant, source)
}

/// Adds the finished child agent `subagent`, whose one item copies the
/// snapshot's first item under the id `item`.
fn with_child(snapshot: &mut Snapshot, item: &str, subagent: &str) {
    let mut child = (*snapshot.items[0]).clone();
    child.id = item.into();
    snapshot.subagents.push(chat::Subagent {
        id: subagent.into(),
        kind: "fixture".into(),
        description: "Child".into(),
        status: chat::ToolStatus::Succeeded,
        model: None,
        waiting: false,
        detail: String::new(),
        background: false,
        items: vec![Arc::new(child)],
    });
}

/// A chat mounted in the test app's focused card and drawn 620 by 720, with
/// one native tree kept across frames as the app keeps it.
pub(super) struct NativeReader {
    pub(super) app: Cagents,
    pub(super) target: Target,
    pub(super) handle: Arc<ClientHandle>,
    renderer: cosmic::Renderer,
    tree: iced::advanced::widget::Tree,
}

/// One laid-out frame of a [`NativeReader`].
pub(super) struct ReaderFrame<'a> {
    element: Element<'a, Message>,
    tree: &'a mut iced::advanced::widget::Tree,
    node: iced::advanced::layout::Node,
    renderer: &'a cosmic::Renderer,
    scroll: widget::Id,
}

impl NativeReader {
    pub(super) fn new(items: &[chat::Item]) -> Self {
        let (app, target, handle) = mounted_chat(items);
        Self {
            app,
            target,
            handle,
            renderer: crate::app::tests::headless_renderer(),
            tree: iced::advanced::widget::Tree::empty(),
        }
    }

    pub(super) fn runtime(&self) -> &Runtime {
        chat_runtime(&self.app, self.target.card)
    }

    pub(super) fn runtime_mut(&mut self) -> &mut Runtime {
        self.app.chat_runtime_mut(self.target).unwrap()
    }

    /// Finishes the chat's pending preparation.
    pub(super) fn drain(&mut self) {
        preparation::drain_fixture(self.runtime_mut());
    }

    /// Publishes the client's snapshot as `edit` changes it, and refreshes.
    pub(super) fn publish(&mut self, edit: impl FnOnce(&mut Snapshot)) {
        let mut snapshot = (*self.handle.snapshot()).clone();
        edit(&mut snapshot);
        self.handle.replace_snapshot_for_test(snapshot);
        self.runtime_mut().refresh();
    }

    /// The next frame, diffed against the kept tree.
    pub(super) fn frame(&mut self) -> ReaderFrame<'_> {
        self.draw(false)
    }

    /// A frame on a new tree, as a pane mounted afresh draws.
    pub(super) fn fresh_frame(&mut self) -> ReaderFrame<'_> {
        self.draw(true)
    }

    pub(super) fn draw(&mut self, fresh: bool) -> ReaderFrame<'_> {
        let mut element = card_view(&self.app, self.target, 620.0);
        if fresh {
            self.tree = iced::advanced::widget::Tree::new(&element);
        } else {
            self.tree.diff(element.as_widget_mut());
        }
        let limits =
            iced::advanced::layout::Limits::new(iced::Size::ZERO, iced::Size::new(620.0, 720.0));
        let node = element
            .as_widget_mut()
            .layout(&mut self.tree, &self.renderer, &limits);
        ReaderFrame {
            element,
            tree: &mut self.tree,
            node,
            renderer: &self.renderer,
            scroll: card_control_id(self.target.card, "chat-transcript"),
        }
    }

    /// Lays out one frame and draws nothing from it.
    pub(super) fn lay_out(&mut self) {
        drop(self.frame());
    }

    /// Scrolls the main transcript to 700, hides and cools the pane until
    /// its cache is empty, and reopens it on a cold placeholder for the same
    /// source. Returns where the reader was.
    pub(super) fn cool_and_reopen(&mut self) -> f32 {
        let expected = {
            let mut frame = self.fresh_frame();
            frame.scroll_to(700.0);
            frame.read().top
            // No subsequent layout: hide immediately after actual navigation.
        };
        assert!(expected > 500.0);
        let snapshot = (*self.runtime().snapshot).clone();
        self.runtime_mut().set_visible(false).unwrap();
        self.runtime_mut().cool();
        preparation::retirement_barrier();
        assert!(self.runtime().cache.is_empty());
        self.runtime_mut().set_visible(true).unwrap();
        // The reopened pane first draws while it waits for its source.
        drop(self.fresh_frame());
        self.handle.replace_snapshot_for_test(snapshot);
        self.runtime_mut().refresh();
        assert!(self.runtime().cache["cold-rich"].placeholder);
        assert!(self.runtime().preparation.contains("cold-rich"));
        expected
    }
}

impl ReaderFrame<'_> {
    pub(super) fn operate(&mut self, operation: &mut dyn iced::advanced::widget::Operation) {
        self.element.as_widget_mut().operate(
            self.tree,
            iced::advanced::Layout::new(&self.node),
            self.renderer,
            operation,
        );
    }

    pub(super) fn probe(&mut self, bottom: Option<f32>) -> Reading {
        let mut probe = ReaderProbe {
            id: self.scroll.clone(),
            bottom,
            reading: None,
            latest_end: false,
        };
        self.operate(&mut probe);
        Reading {
            latest_end: probe.latest_end,
            ..probe.reading.expect("actual native transcript")
        }
    }

    pub(super) fn read(&mut self) -> Reading {
        self.probe(None)
    }

    pub(super) fn scroll_to(&mut self, bottom: f32) {
        self.probe(Some(bottom));
    }

    pub(super) fn redraw(&mut self) -> Vec<Message> {
        self.update(
            iced::Event::Window(iced::window::Event::RedrawRequested(
                std::time::Instant::now(),
            )),
            iced::mouse::Cursor::Unavailable,
        )
    }

    pub(super) fn wheel(&mut self, y: f32) -> Reading {
        let viewport = self.read().viewport;
        drop(self.update(
            iced::Event::Mouse(iced::mouse::Event::WheelScrolled {
                delta: iced::mouse::ScrollDelta::Pixels { x: 0.0, y },
            }),
            iced::mouse::Cursor::Available(viewport.center()),
        ));
        self.read()
    }

    pub(super) fn update(
        &mut self,
        event: iced::Event,
        cursor: iced::mouse::Cursor,
    ) -> Vec<Message> {
        let mut messages = Vec::new();
        self.element.as_widget_mut().update(
            self.tree,
            &event,
            iced::advanced::Layout::new(&self.node),
            cursor,
            self.renderer,
            &mut iced::advanced::clipboard::Null,
            &mut iced::advanced::Shell::new(&mut messages),
            &iced::Rectangle::with_size(self.node.size()),
        );
        messages
    }

    /// Applies `task`'s first effect, which must be a widget operation.
    pub(super) fn apply(&mut self, task: Task<Message>) {
        use iced::futures::StreamExt;
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        executor.block_on(async {
            let mut stream = iced::runtime::task::into_stream(task).expect("a native task");
            let effect = tokio::time::timeout(Duration::from_millis(250), stream.next())
                .await
                .unwrap()
                .expect("a native effect");
            let iced::runtime::Action::Widget(mut operation) = effect else {
                panic!("expected actual widget operation");
            };
            self.operate(operation.as_mut());
        });
        executor.shutdown_background();
    }
}

#[test]
fn page_preview_interest_follows_the_transcript_when_rows_are_evicted() {
    use super::page_preview_tests::shown_page;

    let ids: Vec<_> = (1..=64).map(uuid::Uuid::from_u128).collect();
    let items: Vec<_> = ids.iter().copied().map(shown_page).collect();
    let mut reader = NativeReader::new(&items);
    reader.drain();
    let last = ids[ids.len() - 1];
    let asks = |messages: Vec<Message>, page| {
        messages.into_iter().find_map(|message| match message {
            Message::ChatUi(Action::LoadPagePreview(_, asked, dark)) if asked == page => Some(dark),
            _ => None,
        })
    };
    let dark = asks(reader.frame().redraw(), last).expect("the tail is visible at first");
    let queued = reader.runtime().page_previews.interest(last, dark);
    assert!(queued.in_view());

    assert_eq!(reader.frame().wheel(10_000.0).top, 0.0);
    let first = ids[0];
    let top = reader.frame().redraw();
    assert_eq!(
        asks(top, first),
        Some(dark),
        "the visible head requests its preview"
    );
    assert!(
        !queued.in_view(),
        "an evicted card is ineligible without a hide event"
    );

    let bottom = reader.frame().wheel(-10_000.0);
    assert!((bottom.top - bottom.travel).abs() < 1.0);
    assert_eq!(
        asks(reader.frame().redraw(), last),
        Some(dark),
        "returning reenters sight"
    );
    assert!(queued.in_view());
}

#[test]
fn native_app_reader_survives_cold_source_placeholder_until_actual_preparation_completes() {
    let mut reader = NativeReader::new(&[cold_rich()]);
    let expected = reader.cool_and_reopen();
    reader.lay_out();
    reader.drain();
    assert!(!reader.runtime().cache["cold-rich"].placeholder);
    let actual = reader.frame().read().top;
    assert!(
        (actual - expected).abs() <= 1.0,
        "actual App/native Tree restored {actual} instead of {expected}"
    );
}

/// The mark comes in while the start is out of sight, so nothing the reader
/// sees moves, and then stays. A chat that fits the view has none.
#[test]
fn a_chats_beginning_is_marked_once_it_has_left_the_view() {
    const MARK: &str = "Beginning of chat";
    let turn = |index: usize| {
        [
            said(&format!("asked-{index}"), chat::Role::User, "And then?"),
            said(&format!("told-{index}"), chat::Role::Assistant, "This."),
        ]
    };
    let mut reader = NativeReader::new(&[turn(0), turn(1)].concat());
    reader.drain();
    for _ in 0..3 {
        let mut frame = reader.frame();
        assert_eq!(frame.read().travel, 0.0, "the chat fits the view");
        assert!(!reader_says(&frame).contains(MARK));
        frame.redraw();
    }
    // Then its last page of earlier messages comes, read from its middle.
    reader.publish(|snapshot| {
        snapshot.items = (0..60).flat_map(turn).map(Arc::new).collect();
        snapshot.has_earlier = true;
    });
    reader.drain();
    reader.frame().scroll_to(600.0);
    reader.frame().redraw();
    reader.publish(|snapshot| snapshot.has_earlier = false);
    reader.frame().redraw();
    assert!(reader.runtime().beginning().is_none());
    let before = reader.runtime().scroll_memory.places(None);
    assert!(!before.is_empty());
    reader.lay_out();
    assert_eq!(reader.runtime().beginning().as_deref(), Some(MARK));
    let after = reader.runtime().scroll_memory.places(None);
    for ((row, was, _), (same, is, _)) in before.iter().zip(&after) {
        assert_eq!(row, same);
        assert!((was - is).abs() <= 1.0, "{row} moved from {was} to {is}");
    }
    assert_eq!(reader.frame().wheel(10_000.0).top, 0.0);
    for _ in 0..2 {
        let mut frame = reader.frame();
        assert_eq!(frame.read().top, 0.0);
        assert!(reader_says(&frame).contains(MARK), "it stays once shown");
        frame.redraw();
    }
}

/// Everything the frame's accessibility tree says.
fn reader_says(frame: &ReaderFrame<'_>) -> String {
    let tree = frame.element.as_widget().a11y_nodes(
        iced::advanced::Layout::new(&frame.node),
        frame.tree,
        iced::mouse::Cursor::Unavailable,
    );
    a11y_nodes(&tree)
        .filter_map(|node| node.node().value().or(node.node().label()))
        .collect::<Vec<_>>()
        .join("\n")
}

fn redraw_at(frame: &mut ReaderFrame<'_>, now: std::time::Instant) {
    drop(frame.update(
        iced::Event::Window(iced::window::Event::RedrawRequested(now)),
        iced::mouse::Cursor::Unavailable,
    ));
}

/// While the transcript says that it is loading, nothing else says that the
/// pane is connecting.
#[test]
fn a_conversation_loading_while_it_connects_says_one_thing() {
    let mut reader = NativeReader::new(&[]);
    drop(reader.fresh_frame());
    reader.publish(|snapshot| snapshot.items = vec![Arc::new(cold_rich())]);
    let card = reader.target.card;
    let session = reader.runtime().session.clone();
    drop(
        reader
            .app
            .start_chat(card, session, chat::Intent::Restore, None, false),
    );
    assert!(reader.runtime().cache["cold-rich"].placeholder);

    let opened = std::time::Instant::now();
    let mut frame = reader.frame();
    redraw_at(&mut frame, opened);
    redraw_at(&mut frame, opened + scroll::LOADING_LABEL_DELAY);
    let waiting = reader_says(&frame);
    assert!(waiting.contains(scroll::LOADING_LABEL), "{waiting}");
    assert!(!waiting.contains("Connecting to this"), "{waiting}");
    drop(frame);

    reader.drain();
    let shown = reader_says(&reader.frame());
    assert!(shown.contains("Connecting to this"), "{shown}");
}

#[test]
fn a_conversation_opened_for_the_first_time_shows_its_messages_together() {
    let mut reader = NativeReader::new(&[]);
    // The pane is on screen before any of the conversation arrives.
    drop(reader.fresh_frame());
    reader.publish(|snapshot| {
        snapshot.items = vec![
            Arc::new(said("asked", chat::Role::User, "Read it to me")),
            Arc::new(cold_rich()),
        ];
    });
    assert!(reader.runtime().cache["cold-rich"].placeholder);

    let opened = std::time::Instant::now();
    let mut frame = reader.frame();
    redraw_at(&mut frame, opened);
    let blank = reader_says(&frame);
    assert!(!blank.contains("Loading"), "{blank}");
    assert!(!blank.contains("Read it to me"), "{blank}");
    redraw_at(&mut frame, opened + scroll::LOADING_LABEL_DELAY);
    let waiting = reader_says(&frame);
    assert_eq!(waiting.matches("Loading").count(), 1, "{waiting}");
    assert!(waiting.contains(scroll::LOADING_LABEL), "{waiting}");
    drop(frame);

    reader.drain();
    let mut frame = reader.frame();
    redraw_at(&mut frame, opened + 2 * scroll::LOADING_LABEL_DELAY);
    let shown = reader_says(&frame);
    assert!(!shown.contains("Loading"), "{shown}");
    // It is longer than the pane, and is read from its beginning.
    assert!(shown.contains("Reading paragraph 0000"), "{shown}");
    assert!(!shown.contains("Reading paragraph 0079"), "{shown}");
}

/// A chat that opens waits for no answer that is still being written, but one
/// that opens at its end does: the answer can be longer than the pane.
#[test]
fn a_chat_left_at_its_end_waits_for_the_answer_that_is_being_written() {
    let mut reader = NativeReader::new(&[]);
    reader.publish(|snapshot| {
        snapshot.items = vec![
            Arc::new(said("asked", chat::Role::User, "Read it to me")),
            Arc::new(cold_rich()),
        ];
    });
    // Only now, as such an answer is prepared in the same update if it can be.
    Arc::make_mut(&mut reader.runtime_mut().snapshot).busy = true;
    assert!(reader.runtime().cache["cold-rich"].placeholder);
    let memory = &reader.runtime().scroll_memory;
    memory.request_edge(None, scroll::Edge::End);
    assert!(memory.unread(None));

    let mut frame = reader.fresh_frame();
    redraw_at(&mut frame, std::time::Instant::now());
    let waiting = reader_says(&frame);
    assert!(!waiting.contains("Read it to me"), "{waiting}");
    drop(frame);

    reader.drain();
    reader.lay_out();
    let reading = reader.runtime().scroll_memory.reading(None).unwrap();
    assert!(reading.at_end);
}

#[test]
fn an_answer_that_arrives_while_read_hides_nothing() {
    let mut reader = NativeReader::new(&[said("asked", chat::Role::User, "Read it to me")]);
    reader.drain();
    drop(reader.fresh_frame());
    reader.publish(|snapshot| snapshot.items.push(Arc::new(cold_rich())));
    assert!(reader.runtime().cache["cold-rich"].placeholder);
    let frame = reader.frame();
    let shown = reader_says(&frame);
    assert!(shown.contains("Read it to me"), "{shown}");
}

// Task::batch wraps even zero effects in Some(empty stream). Observe the
// real native task protocol instead of its optional stream representation.
fn native_task_emits_nothing(task: Task<Message>) -> bool {
    use iced::futures::StreamExt;
    let Some(mut stream) = iced::runtime::task::into_stream(task) else {
        return true;
    };
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let empty = executor.block_on(async {
        tokio::time::timeout(Duration::from_millis(250), stream.next())
            .await
            .expect("empty native effect stream must settle")
            .is_none()
    });
    executor.shutdown_background();
    empty
}

#[test]
fn native_paginated_latest_waits_for_newest_source_after_ack_and_preserves_child_and_failure_readers()
 {
    use iced::futures::StreamExt;
    for case in ["success-main", "failure-main", "success-child"] {
        let mut reader = NativeReader::new(&[cold_rich()]);
        let target = reader.target;
        reader.publish(|initial| {
            initial.generation = 10;
            initial.has_later = true;
            with_child(initial, "child-rich", "selected-child");
        });
        reader.drain();
        let expected = reader.cool_and_reopen();
        drop(reader.app.handle_chat_ui(Action::Latest(target)));
        let pending = reader
            .runtime()
            .commands
            .in_flight()
            .expect("actual Latest dispatch");
        assert_eq!(pending.page, Some(Page::Latest));
        let pending_id = pending.id;
        assert_eq!(
            reader.runtime().scroll_memory.edge(None),
            Some(scroll::Edge::Latest)
        );
        if case == "success-child" {
            drop(reader.app.handle_chat_ui(Action::SelectSubagent(
                target,
                Some("selected-child".into()),
            )));
            reader.drain();
            reader.frame().scroll_to(300.0);
        }
        let child_before = (case == "success-child").then(|| reader.frame().read());
        let completion = reader.app.handle_chat_ui(Action::CommandFinished(
            target,
            pending_id,
            if case == "failure-main" {
                Err("Fixture newest-history request failed".into())
            } else {
                Ok(())
            },
        ));
        if case == "success-main" {
            assert_eq!(
                reader.runtime().snapshot.generation,
                10,
                "ACK is not newer history arrival"
            );
            assert!(reader.runtime().snapshot.has_later);
            assert_eq!(reader.runtime().page_request, Some((Page::Latest, 10)));
            let mut placeholder = reader.frame();
            let before = placeholder.read();
            assert_eq!((before.top, before.travel), (0.0, 0.0));
            let executor = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            executor.block_on(async {
                let mut stream = iced::runtime::task::into_stream(completion)
                    .expect("real successful PageLatest completion effects");
                let mut native_snap = false;
                while let Ok(Some(effect)) =
                    tokio::time::timeout(Duration::from_millis(250), stream.next()).await
                {
                    if let iced::runtime::Action::Widget(mut operation) = effect {
                        placeholder.operate(operation.as_mut());
                        native_snap = true;
                    }
                }
                assert!(
                    native_snap,
                    "success uses actual typed native edge operation"
                );
            });
            executor.shutdown_background();
            assert_eq!(
                placeholder.read(),
                before,
                "fitting ACK operation cannot establish source arrival"
            );
        } else {
            assert!(
                native_task_emits_nothing(completion),
                "failed or child-selected ACK emits no native scroll"
            );
        }
        if case == "failure-main" {
            assert_eq!(reader.runtime().scroll_memory.edge(None), None);
            assert!(reader.runtime().page_request.is_none());
            reader.drain();
            let actual = reader.frame().read();
            assert!(
                (actual.top - expected).abs() <= 1.0,
                "failed Latest preserves old native reading anchor"
            );
            assert!(!actual.latest_end);
            continue;
        }
        reader.drain();
        let old = reader.frame().read();
        assert!(
            old.travel > 500.0 && !old.latest_end,
            "actual old-generation Ready is large and has no newest end marker"
        );
        if let Some(before) = child_before {
            assert_eq!(
                old, before,
                "old parent ACK/Ready cannot move selected child"
            );
        }
        assert_eq!(
            reader.runtime().scroll_memory.edge(None),
            Some(scroll::Edge::Latest),
            "old source Ready cannot fulfill explicit Latest"
        );
        if case == "success-main" {
            let home = reader
                .app
                .chat_scroll_key(&key_press(keyboard::key::Named::Home))
                .expect("actual Home dispatch after ACK");
            assert_eq!(
                reader.runtime().scroll_memory.edge(None),
                Some(scroll::Edge::Start)
            );
            {
                let mut at_home = reader.frame();
                at_home.apply(home);
                assert_eq!(at_home.read().top, 0.0);
            }
            let dispatched = reader.runtime().next_command;
            drop(reader.app.handle_chat_ui(Action::Latest(target)));
            assert_eq!(
                reader.runtime().next_command,
                dispatched,
                "post-ACK repeated Latest coalesces the existing request"
            );
            assert!(reader.runtime().commands.is_idle());
            assert_eq!(reader.runtime().page_request, Some((Page::Latest, 10)));
            assert_eq!(
                reader.runtime().scroll_memory.edge(None),
                Some(scroll::Edge::Latest),
                "post-ACK explicit Latest supersedes actual Home even while provider request coalesces"
            );
        }

        reader.publish(|latest| {
            latest.generation = 11;
            latest.has_later = false;
            latest.history_loading = false;
            let ItemContent::Text { text, .. } = &mut Arc::make_mut(&mut latest.items[0]).content
            else {
                panic!("text fixture");
            };
            for index in 80..120 {
                text.push_str(&format!(
                    "\n\n## Newest section {index:04}\n\n{}\n\n",
                    "new authoritative source ".repeat(12)
                ));
            }
            text.push_str(&format!("\n\n{LATEST_END}\n"));
        });
        assert_eq!(reader.runtime().snapshot.generation, 11);
        assert!(!reader.runtime().snapshot.has_later);
        assert!(reader.runtime().page_request.is_none());
        if let Some(before) = child_before {
            assert_eq!(
                reader.frame().read(),
                before,
                "parent ACK/newest source cannot move selected child"
            );
            drop(
                reader
                    .app
                    .handle_chat_ui(Action::SelectSubagent(target, None)),
            );
        }
        assert!(
            reader.runtime().cache["cold-rich"].placeholder,
            "newest source uses real cold preparation"
        );
        reader.lay_out();
        reader.drain();
        assert!(!reader.runtime().cache["cold-rich"].placeholder);
        let actual = reader.frame().read();
        assert!(
            actual.travel > 500.0 && (actual.top - actual.travel).abs() <= 1.0 && actual.latest_end,
            "actual newest-generation Ready must mount its end marker at native end, got {actual:?}, old reading top {expected}"
        );
    }
}

#[test]
fn native_deferred_latest_fetch_preserves_later_home_and_wheel_across_replacement_source() {
    use iced::futures::StreamExt;
    for case in [
        "home",
        "wheel",
        "child",
        "failure",
        "follow",
        "ordinary",
        "coalesced",
        "intermediate",
        "find",
    ] {
        let old = (0..100)
            .map(|index| format!("## Old {index}\n\n{}\n\n", "reader source ".repeat(12)))
            .collect::<String>();
        let mut reader = NativeReader::new(&[said("old-window-only", chat::Role::Assistant, old)]);
        let target = reader.target;
        reader.publish(|initial| {
            initial.generation = 10;
            initial.has_later = true;
            with_child(initial, "unrelated-child", "child");
        });
        reader.drain();
        {
            let mut frame = reader.fresh_frame();
            frame.scroll_to(700.0);
            assert!(frame.read().top > 500.0);
        }
        let unrelated = if matches!(case, "ordinary" | "coalesced") {
            None
        } else {
            drop(reader.app.chat_send(
                target,
                Command::SetPermissionMode {
                    mode: "manual".into(),
                },
                false,
            ));
            Some(reader.runtime().commands.in_flight().unwrap().id)
        };
        drop(reader.app.handle_chat_ui(Action::Latest(target)));
        if unrelated.is_some() {
            assert_eq!(
                reader.runtime().deferred_page,
                Some(HistoryNavigation::Latest)
            );
        }
        assert_eq!(
            reader.runtime().scroll_memory.edge(None),
            Some(scroll::Edge::Latest)
        );
        let mut find_guard = None;
        let expected;
        if case == "find" {
            // Accept a real Find query before certifying its navigation
            // guard; refresh correctly cancels navigation without a query.
            drop(find_navigation::find_for_test(
                &mut reader.app,
                target,
                "Old 50".into(),
            ));
            let (catalog, _) = reader.runtime().selection_document();
            let (_, identity, _) = catalog
                .owned_search_blocks(&HashSet::from(["old-window-only".into()]))
                .into_iter()
                .find(|(_, _, text)| text.as_ref() == "Old 50")
                .expect("actual prepared Find heading");
            let intent = reader.runtime().find_navigation.guard();
            let epoch = reader.runtime().find_navigation.document_epoch();
            let mut frame = reader.frame();
            let executor = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let location = executor.block_on(async {
                let mut stream = iced::runtime::task::into_stream(scroll::locate_logical(
                    target,
                    "old-window-only".into(),
                    identity,
                    0,
                ))
                .unwrap();
                tokio::time::timeout(Duration::from_secs(2), async {
                    while let Some(effect) = stream.next().await {
                        match effect {
                            iced::runtime::Action::Widget(mut operation) => {
                                frame.operate(operation.as_mut());
                                let _ = operation.finish();
                            }
                            iced::runtime::Action::Output(location) => {
                                return location.expect("actual native Find location");
                            }
                            _ => {}
                        }
                    }
                    panic!("actual locator completion");
                })
                .await
                .unwrap()
            });
            executor.block_on(async {
                let task =
                    scroll::apply_find_location(target, location, intent.clone(), Some(epoch));
                let mut stream = iced::runtime::task::into_stream(task).unwrap();
                let effect = tokio::time::timeout(Duration::from_millis(250), stream.next())
                    .await
                    .unwrap()
                    .unwrap();
                let iced::runtime::Action::Widget(mut operation) = effect else {
                    panic!("actual Find widget operation")
                };
                frame.operate(operation.as_mut());
                let _ = operation.finish();
            });
            executor.shutdown_background();
            let after = frame.read();
            assert!(
                after.top > 500.0 && after.top < after.travel,
                "actual accepted Find owns an interior reader"
            );
            assert!(intent.document_current(epoch));
            find_guard = Some((intent, epoch));
            expected = Some(after.top);
        } else if case == "follow" {
            expected = None;
        } else if case == "wheel" {
            let mut frame = reader.frame();
            let before = frame.read();
            let mut messages = vec![];
            let now = iced::time::Instant::now();
            for event in [
                iced::Event::Mouse(iced::mouse::Event::WheelScrolled {
                    delta: iced::mouse::ScrollDelta::Lines { x: 0.0, y: 3.0 },
                }),
                iced::Event::Window(iced::window::Event::RedrawRequested(now)),
                iced::Event::Window(iced::window::Event::RedrawRequested(
                    now + std::time::Duration::from_millis(200),
                )),
            ] {
                frame.element.as_widget_mut().update(
                    frame.tree,
                    &event,
                    iced::advanced::Layout::new(&frame.node),
                    iced::mouse::Cursor::Available(before.viewport.center()),
                    frame.renderer,
                    &mut iced::advanced::clipboard::Null,
                    &mut iced::advanced::Shell::new(&mut messages),
                    &before.viewport,
                );
            }
            let after = frame.read();
            assert!(
                after.top > 0.0 && after.top < before.top,
                "actual wheel moved native reader"
            );
            expected = Some(after.top);
        } else {
            for repetition in 0..if case == "coalesced" { 2 } else { 1 } {
                if repetition == 1 {
                    let count = reader.runtime().next_command;
                    drop(reader.app.handle_chat_ui(Action::Latest(target)));
                    assert_eq!(
                        reader.runtime().next_command,
                        count,
                        "explicit Latest coalesces accepted fetch"
                    );
                    assert_eq!(
                        reader.runtime().scroll_memory.edge(None),
                        Some(scroll::Edge::Latest)
                    );
                }
                let home = reader
                    .app
                    .chat_scroll_key(&key_press(keyboard::key::Named::Home))
                    .expect("actual later Home dispatch");
                let mut frame = reader.frame();
                frame.apply(home);
                assert_eq!(frame.read().top, 0.0);
            }
            expected = Some(0.0);
        }
        if let Some(unrelated) = unrelated {
            assert_eq!(
                reader.runtime().deferred_page,
                Some(HistoryNavigation::Latest),
                "reader intent cannot cancel the fetch"
            );
            drop(
                reader
                    .app
                    .handle_chat_ui(Action::CommandFinished(target, unrelated, Ok(()))),
            );
        }
        if let Some((intent, epoch)) = &find_guard {
            assert!(
                intent.document_current(*epoch),
                "resuming the deferred FETCH cannot cancel current Find intent/document"
            );
        }
        let fetch = reader
            .runtime()
            .commands
            .in_flight()
            .expect("deferred FETCH resumed despite later reader intent");
        assert_eq!(fetch.page, Some(Page::Latest));
        let fetch_id = fetch.id;
        assert_eq!(reader.runtime().page_request, Some((Page::Latest, 10)));
        if expected.is_some() {
            assert_ne!(
                reader.runtime().scroll_memory.edge(None),
                Some(scroll::Edge::Latest)
            );
        }
        let mut child_before = None;
        if case == "child" {
            drop(
                reader
                    .app
                    .handle_chat_ui(Action::SelectSubagent(target, Some("child".into()))),
            );
            reader.drain();
            let mut frame = reader.frame();
            frame.scroll_to(300.0);
            child_before = Some(frame.read().top);
        }
        drop(reader.app.handle_chat_ui(Action::CommandFinished(
            target,
            fetch_id.wrapping_add(1),
            Ok(()),
        )));
        assert_eq!(
            reader.runtime().commands.in_flight().unwrap().id,
            fetch_id,
            "stale ACK cannot consume the actual fetch"
        );
        let ack = reader.app.handle_chat_ui(Action::CommandFinished(
            target,
            fetch_id,
            if case == "failure" {
                Err("fixture latest failed".into())
            } else {
                Ok(())
            },
        ));
        if let Some((intent, epoch)) = &find_guard {
            assert!(
                intent.document_current(*epoch),
                "PageLatest ACK cannot invalidate current accepted Find"
            );
        }
        if expected.is_some() {
            assert!(
                native_task_emits_nothing(ack),
                "resumed fetch cannot issue a new reader snap"
            );
        }
        if case == "failure" {
            assert_eq!(reader.frame().read().top, expected.unwrap());
            continue;
        }
        if case == "intermediate" {
            reader.publish(|intermediate| {
                intermediate.generation = 11;
                intermediate.has_later = true;
                intermediate.history_loading = false;
                Arc::make_mut(&mut intermediate.items[0]).id = "intermediate-no-old-ids".into();
            });
            assert!(
                reader.runtime().page_request.is_none(),
                "existing Runtime clears page metadata on intermediate source"
            );
            reader.lay_out();
            reader.drain();
            assert_eq!(
                reader.frame().read().top,
                expected.unwrap(),
                "intermediate replacement also preserves Home"
            );
        }
        reader.publish(|latest| {
            latest.generation = if case == "intermediate" { 12 } else { 11 };
            latest.has_later = false;
            latest.history_loading = false;
            let replacement = Arc::make_mut(&mut latest.items[0]);
            replacement.id = "replacement-with-no-old-ids".into();
            let ItemContent::Text { text, .. } = &mut replacement.content else {
                panic!("text fixture")
            };
            *text = (0..120)
                .map(|index| format!("## New {index}\n\n{}\n\n", "replacement source ".repeat(12)))
                .collect();
        });
        assert!(reader.runtime().page_request.is_none());
        if let Some(before) = child_before {
            assert_eq!(
                reader.frame().read().top,
                before,
                "main replacement token cannot move selected child"
            );
            drop(
                reader
                    .app
                    .handle_chat_ui(Action::SelectSubagent(target, None)),
            );
        }
        assert!(reader.runtime().cache["replacement-with-no-old-ids"].placeholder);
        reader.lay_out();
        reader.drain();
        let actual = reader.frame().read();
        assert!(actual.travel > 500.0);
        if let Some(expected) = expected {
            assert!(
                (actual.top - expected).abs() <= 1.0,
                "{case}: replacement top {} must preserve later reader {expected}",
                actual.top
            );
        } else {
            assert!(
                (actual.top - actual.travel).abs() <= 1.0,
                "unsuperseded Latest still follows newest source"
            );
        }
    }
}

#[test]
fn native_app_dispatches_home_end_and_latest_while_cold_placeholder_fits() {
    for command in ["Home", "End", "Latest"] {
        fn dispatch(app: &mut Cagents, target: Target, command: &str) -> Task<Message> {
            if command == "Latest" {
                app.handle_chat_ui(Action::Latest(target))
            } else {
                let key = if command == "Home" {
                    keyboard::key::Named::Home
                } else {
                    keyboard::key::Named::End
                };
                app.chat_scroll_key(&key_press(key))
                    .expect("actual chat keyboard dispatch")
            }
        }
        let mut reader = NativeReader::new(&[cold_rich()]);
        let target = reader.target;
        reader.publish(|seeded| with_child(seeded, "child-rich", "selected-child"));
        reader.drain();
        let expected = reader.cool_and_reopen();
        let stale = Target {
            generation: target.generation + 1,
            ..target
        };
        assert!(
            native_task_emits_nothing(reader.app.handle_chat_ui(Action::Latest(stale))),
            "stale generation cannot emit a card-ID-only scroll operation"
        );
        assert_eq!(reader.runtime().scroll_memory.edge(None), None);
        let task = dispatch(&mut reader.app, target, command);
        {
            let mut placeholder = reader.frame();
            let before = placeholder.read();
            assert_eq!(
                (before.top, before.travel),
                (0.0, 0.0),
                "actual cold App placeholder fits"
            );
            placeholder.apply(task);
            assert_eq!(
                placeholder.read(),
                before,
                "actual fitting snap has unchanged native translation"
            );
        }
        reader.drain();
        assert!(!reader.runtime().cache["cold-rich"].placeholder);
        let actual = reader.frame().read();
        assert!(
            actual.travel > 500.0,
            "actual authoritative Ready remains the large transcript"
        );
        assert!(
            (actual.top
                - if command == "Home" {
                    0.0
                } else {
                    actual.travel
                })
            .abs()
                <= 1.0,
            "actual App/native Tree {command} produced {actual:?} instead of the explicit edge (old reading top {expected})"
        );
        let held = dispatch(&mut reader.app, target, command);
        drop(reader.app.handle_chat_ui(Action::SelectSubagent(
            target,
            Some("selected-child".into()),
        )));
        reader.drain();
        {
            let mut child = reader.frame();
            child.scroll_to(300.0);
            let before = child.read();
            assert!(before.top > 500.0 && before.top < before.travel);
            child.apply(held);
            assert_eq!(
                child.read(),
                before,
                "held parent Home/End/Latest cannot affect selected child"
            );
        }
        assert_eq!(
            reader.runtime().scroll_memory.edge(Some("selected-child")),
            None
        );
        assert_eq!(
            reader.runtime().scroll_memory.edge(None),
            Some(if command == "Home" {
                scroll::Edge::Start
            } else if command == "Latest" {
                scroll::Edge::Latest
            } else {
                scroll::Edge::End
            })
        );
        drop(
            reader
                .app
                .handle_chat_ui(Action::SelectSubagent(target, None)),
        );
        reader.drain();
        let actual = reader.frame().read();
        assert!(actual.travel > 500.0);
        assert!(
            (actual.top
                - if command == "Home" {
                    0.0
                } else {
                    actual.travel
                })
            .abs()
                <= 1.0,
            "original selected context retains its own explicit edge"
        );
    }
}

/// Pressing Escape with nothing to close or stop leaves the keyboard in the
/// message box; Page Up, Page Down, Home and End still reach the
/// conversation from there, including while a draft is read-only.
#[test]
fn composer_scroll_keys_move_the_conversation_while_keeping_keyboard_focus() {
    use crate::app::dialog_ui::tests::focus_after_key;
    use iced::keyboard::{Event, Modifiers, key::Named};

    let mut reader = NativeReader::new(&[cold_rich()]);
    let target = reader.target;
    let card = target.card;
    let composer = card_control_id(card, "chat-composer");
    reader.drain();

    let press = |key: Named, with: Modifiers| {
        let mut event = key_press(key);
        if let Event::KeyPressed { modifiers, .. } = &mut event {
            *modifiers = with;
        }
        event
    };

    // Start in the middle of the transcript so Page Up, Page Down, Home and
    // End each have room to move it.
    let start = {
        let mut frame = reader.fresh_frame();
        frame.scroll_to(700.0);
        let reading = frame.read();
        assert!(reading.top > 500.0 && reading.top < reading.travel);
        reading
    };

    // Escape with nothing to close or stop leaves focus in the empty message
    // box, and Page Up / Page Down / Home / End all leave it uncaptured and
    // scroll the conversation.
    let (focused, captured) = focus_after_key(
        card_view(&reader.app, target, 620.0),
        composer.clone(),
        press(Named::Escape, Modifiers::empty()),
    );
    assert!(!captured);
    assert_eq!(focused, Some(composer.clone()));

    let page_up = press(Named::PageUp, Modifiers::empty());
    let (focused, captured) = focus_after_key(
        card_view(&reader.app, target, 620.0),
        composer.clone(),
        page_up.clone(),
    );
    assert!(!captured);
    assert_eq!(focused, Some(composer.clone()));
    let task = reader
        .app
        .chat_scroll_key(&page_up)
        .expect("plain Page Up scrolls the conversation");
    let after_up = {
        let mut frame = reader.frame();
        frame.apply(task);
        frame.read()
    };
    assert!(after_up.top < start.top, "{after_up:?} vs {start:?}");

    let page_down = press(Named::PageDown, Modifiers::empty());
    assert!(
        !key_control(
            card_view(&reader.app, target, 620.0),
            composer.clone(),
            page_down.clone(),
        )
        .1
    );
    let task = reader
        .app
        .chat_scroll_key(&page_down)
        .expect("plain Page Down scrolls the conversation");
    let after_down = {
        let mut frame = reader.frame();
        frame.apply(task);
        frame.read()
    };
    assert!(
        after_down.top > after_up.top,
        "{after_down:?} vs {after_up:?}"
    );

    let home = press(Named::Home, Modifiers::empty());
    assert!(
        !key_control(
            card_view(&reader.app, target, 620.0),
            composer.clone(),
            home.clone(),
        )
        .1
    );
    let task = reader
        .app
        .chat_scroll_key(&home)
        .expect("plain Home on an empty draft scrolls to the start");
    {
        let mut frame = reader.frame();
        frame.apply(task);
        assert_eq!(frame.read().top, 0.0);
    }

    let end = press(Named::End, Modifiers::empty());
    assert!(
        !key_control(
            card_view(&reader.app, target, 620.0),
            composer.clone(),
            end.clone(),
        )
        .1
    );
    let task = reader
        .app
        .chat_scroll_key(&end)
        .expect("plain End on an empty draft scrolls to the end");
    {
        let mut frame = reader.frame();
        frame.apply(task);
        let reading = frame.read();
        assert!((reading.top - reading.travel).abs() <= 1.0, "{reading:?}");
    }

    // Once there is a draft, plain Home and End move the caret in it instead
    // of scrolling, while plain Page Up / Page Down still scroll.
    reader
        .runtime_mut()
        .replace_draft(text_editor::Content::with_text("Line one\nLine two"));
    for key in [Named::Home, Named::End] {
        let (messages, captured) = key_control(
            card_view(&reader.app, target, 620.0),
            composer.clone(),
            press(key, Modifiers::empty()),
        );
        assert!(captured, "{key:?} moves the caret in a non-empty draft");
        assert!(
            matches!(
                messages.as_slice(),
                [Message::ChatUi(Action::Composer(
                    found,
                    text_editor::Action::Move(_)
                ))] if *found == target
            ),
            "{key:?}: {messages:?}"
        );
    }

    // While the draft is read-only (for example, while the conversation
    // closes or changes hands), Escape still keeps focus in the message box,
    // plain Page Up / Page Down and primary+Home / End still scroll the
    // conversation, and plain Home / End and Shift-selection stay in the
    // draft.
    reader.app.chat_ui.phases.insert(
        card,
        super::super::Phase::Closing {
            target,
            restart: None,
        },
    );
    assert!(reader.app.chat_composer_read_only(card));
    let read_only_start = {
        let mut frame = reader.frame();
        frame.scroll_to(700.0);
        frame.read()
    };

    let (focused, captured) = focus_after_key(
        card_view(&reader.app, target, 620.0),
        composer.clone(),
        press(Named::Escape, Modifiers::empty()),
    );
    assert!(!captured);
    assert_eq!(focused, Some(composer.clone()));

    let (focused, captured) = focus_after_key(
        card_view(&reader.app, target, 620.0),
        composer.clone(),
        page_up.clone(),
    );
    assert!(
        !captured,
        "read-only composer leaves plain Page Up uncaptured"
    );
    assert_eq!(focused, Some(composer.clone()));
    let task = reader
        .app
        .chat_scroll_key(&page_up)
        .expect("plain Page Up scrolls from a read-only composer");
    let after_ro_up = {
        let mut frame = reader.frame();
        frame.apply(task);
        frame.read()
    };
    assert!(
        after_ro_up.top < read_only_start.top,
        "{after_ro_up:?} vs {read_only_start:?}"
    );

    assert!(
        !key_control(
            card_view(&reader.app, target, 620.0),
            composer.clone(),
            page_down.clone(),
        )
        .1,
        "read-only composer leaves plain Page Down uncaptured"
    );
    let task = reader
        .app
        .chat_scroll_key(&page_down)
        .expect("plain Page Down scrolls from a read-only composer");
    let after_ro_down = {
        let mut frame = reader.frame();
        frame.apply(task);
        frame.read()
    };
    assert!(
        after_ro_down.top > after_ro_up.top,
        "{after_ro_down:?} vs {after_ro_up:?}"
    );

    let primary_home = press(Named::Home, Modifiers::COMMAND);
    assert!(
        !key_control(
            card_view(&reader.app, target, 620.0),
            composer.clone(),
            primary_home.clone(),
        )
        .1,
        "read-only composer leaves Ctrl/Cmd+Home uncaptured"
    );
    let task = reader
        .app
        .chat_scroll_key(&primary_home)
        .expect("Ctrl/Cmd+Home scrolls to start from a read-only composer");
    {
        let mut frame = reader.frame();
        frame.apply(task);
        assert_eq!(frame.read().top, 0.0);
    }

    let primary_end = press(Named::End, Modifiers::COMMAND);
    assert!(
        !key_control(
            card_view(&reader.app, target, 620.0),
            composer.clone(),
            primary_end.clone(),
        )
        .1,
        "read-only composer leaves Ctrl/Cmd+End uncaptured"
    );
    let task = reader
        .app
        .chat_scroll_key(&primary_end)
        .expect("Ctrl/Cmd+End scrolls to end from a read-only composer");
    {
        let mut frame = reader.frame();
        frame.apply(task);
        let reading = frame.read();
        assert!((reading.top - reading.travel).abs() <= 1.0, "{reading:?}");
    }

    // Plain Home / End and Shift-selection stay in the read-only draft.
    for (key, modifiers) in [
        (Named::Home, Modifiers::empty()),
        (Named::End, Modifiers::empty()),
        (Named::PageUp, Modifiers::SHIFT),
        (Named::PageDown, Modifiers::SHIFT),
        (Named::Home, Modifiers::COMMAND | Modifiers::SHIFT),
        (Named::End, Modifiers::COMMAND | Modifiers::SHIFT),
    ] {
        let (messages, captured) = key_control(
            card_view(&reader.app, target, 620.0),
            composer.clone(),
            press(key, modifiers),
        );
        assert!(
            captured,
            "{modifiers:?}+{key:?} stays in the read-only draft"
        );
        assert!(
            matches!(
                messages.as_slice(),
                [Message::ChatUi(Action::ReadComposer(found, _))] if *found == target
            ),
            "{modifiers:?}+{key:?}: {messages:?}"
        );
    }
}

#[test]
/// A subagent's transcript is headed by whose it is, and the header's way
/// back, marked with what the conversation itself waits on, returns to the
/// conversation through the full chat hierarchy in a narrow pane.
fn native_child_header_returns_to_the_conversation_through_a_real_narrow_rebuild_with_approval() {
    use iced::advanced::clipboard;
    use iced::runtime::user_interface::{Cache, UserInterface};
    let thought = chat::Item {
        id: "live-thought".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Text {
            text: "Inspecting compact tools and native agent tabs.".into(),
            thinking: true,
            phase: chat::Phase::Commentary,
        },
        at: None,
        started_at: None,
    };
    let (mut live, _handle) = frame_cost::live_runtime(&[thought]);
    let mut app = crate::app::tests::context_inspector_test_app(true);
    let mut target = live.target;
    target.card = app.workspace.focused().unwrap();
    live.target = target;
    live.session.launch.provider = Provider::Codex;
    live.expanded.edit().insert("live-thought".into());
    let mut child = native_child_fixture();
    child.waiting = true;
    child.model = Some("gpt-fixture-mini".into());
    child.detail = "Waiting for your permission".into();
    let snapshot = Arc::make_mut(&mut live.snapshot);
    snapshot.busy = true;
    snapshot.subagents.push(child);
    snapshot.requests.push(chat::Request {
        kind: crate::chat::RequestKind::Approval,
        id: "child-approval".into(),
        title: "Child agent · Command approval".into(),
        description: "printf native-fixture".into(),
        fields: Vec::new(),
        actions: vec![
            chat::Choice {
                id: "decline".into(),
                label: "Deny".into(),
                description: String::new(),
            },
            chat::Choice {
                id: "accept".into(),
                label: "Allow once".into(),
                description: String::new(),
            },
        ],
        subject: None,
    });
    app.card_state_mut(target.card).unwrap().kind = CardKind::Chat(live.session.clone());
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(live)));
    drop(app.handle_chat_ui(Action::SelectSubagent(target, Some("native-child".into()))));
    let mut renderer = crate::app::tests::headless_renderer();
    let size = iced::Size::new(360.0, 720.0);
    let ui = UserInterface::build(
        card_view(&app, target, 360.0),
        size,
        Cache::new(),
        &mut renderer,
    );
    let accessible = ui.a11y_nodes(iced::mouse::Cursor::Unavailable);
    let labels: Vec<_> = a11y_nodes(&accessible)
        .filter_map(|node| node.node().label().map(str::to_owned))
        .collect();
    // The header names the subagent shown, and the main conversation's
    // request, which its transcript does not show, marks the way back.
    let back = a11y_nodes(&accessible)
        .find(|node| {
            node.node().role() == iced_accessibility::accesskit::Role::Button
                && node.node().label() == Some("Back to the chat: Waiting for your permission")
        })
        .and_then(|node| node.node().bounds())
        .unwrap_or_else(|| panic!("a way back: {labels:?}"));
    assert!(
        back.x0 >= 0.0 && back.x1 <= f64::from(size.width),
        "the way back {back:?} fits the narrow pane"
    );
    assert!(
        !labels
            .iter()
            .any(|label| label.starts_with("All subagents")),
        "no strip of subagent tabs: {labels:?}"
    );
    let cache = ui.into_cache();
    let pointer = iced::Point::new(
        (back.x0 + back.x1) as f32 / 2.0,
        (back.y0 + back.y1) as f32 / 2.0,
    );
    let mut messages = Vec::new();
    let mut ui = UserInterface::build(card_view(&app, target, 360.0), size, cache, &mut renderer);
    ui.update(
        &[
            iced::Event::Mouse(iced::mouse::Event::CursorMoved { position: pointer }),
            iced::Event::Mouse(iced::mouse::Event::ButtonPressed(iced::mouse::Button::Left)),
        ],
        iced::mouse::Cursor::Available(pointer),
        &mut renderer,
        &mut clipboard::Null,
        &mut messages,
    );
    // This is the actual UserInterface cache extraction/rebuild path used
    // after the press requests a native redraw.
    let cache = ui.into_cache();
    let mut ui = UserInterface::build(card_view(&app, target, 360.0), size, cache, &mut renderer);
    ui.update(
        &[iced::Event::Mouse(iced::mouse::Event::ButtonReleased(
            iced::mouse::Button::Left,
        ))],
        iced::mouse::Cursor::Available(pointer),
        &mut renderer,
        &mut clipboard::Null,
        &mut messages,
    );
    drop(ui);
    let back = messages
        .into_iter()
        .find_map(|message| match message {
            Message::ChatUi(action @ Action::SelectSubagent(_, None)) => Some(action),
            _ => None,
        })
        .expect("the way back publishes through the full chat hierarchy");
    drop(app.handle_chat_ui(back));
    assert_eq!(chat_runtime(&app, target.card).selected_subagent, None);
}

#[test]
fn live_reasoning_disclosure_toggles_through_actions_and_retains_streaming_choice() {
    use iced::advanced::{Layout, layout, widget::Tree};
    let item = chat::Item {
        id: "live-thought".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Text {
            text: "Secret reasoning body".into(),
            thinking: true,
            phase: chat::Phase::Commentary,
        },
        at: None,
        started_at: None,
    };
    let (mut live, handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
    Arc::make_mut(&mut live.snapshot).busy = true;
    let mut app = crate::app::tests::context_inspector_test_app(true);
    let target = mount_focused(&mut app, live);
    let renderer = crate::app::tests::headless_renderer();
    let view = |app: &Cagents| {
        let runtime = chat_runtime(app, target.card);
        let item = &runtime.snapshot.items[0];
        runtime.text_view(
            0,
            item,
            &runtime.cache[&item.id],
            turn::Slot::Thinking,
            design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT),
        )
    };
    let mut tree = Tree::new(view(&app).as_widget());
    for (step_index, expanded) in [false, true, true, false].into_iter().enumerate() {
        assert_eq!(
            chat_runtime(&app, target.card)
                .expanded
                .contains("live-thought"),
            expanded,
            "the actual Toggle action controls the disclosure state"
        );
        let mut element = view(&app);
        tree.diff(element.as_widget_mut());
        let viewport = iced::Rectangle::with_size(iced::Size::new(600.0, 800.0));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, viewport.size()),
        );
        let rendered = operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            PlacedProse::default(),
        );
        let values: Vec<_> = rendered
            .0
            .into_iter()
            .filter(|(_, bounds)| {
                bounds.width > 0.0
                    && bounds.height > 0.0
                    && bounds.y < viewport.height
                    && bounds.y + bounds.height > 0.0
            })
            .map(|(text, _)| text)
            .collect();
        assert_eq!(
            values
                .iter()
                .any(|value| value.contains("Secret reasoning body")),
            expanded,
            "step={step_index} expanded={expanded} markdown_items={} rendered={values:?}",
            chat_runtime(&app, target.card).cache["live-thought"]
                .markdown
                .items()
                .len()
        );
        if expanded && !values.iter().any(|value| value.contains("streamed detail")) {
            // Publish a live delta while open, then keep the same widget tree.
            let runtime = app.chat_runtime_mut(target).unwrap();
            let mut snapshot = runtime.snapshot.as_ref().clone();
            let mut item = snapshot.items[0].as_ref().clone();
            if let ItemContent::Text { text, .. } = &mut item.content {
                text.push_str(" streamed detail");
            }
            snapshot.items[0] = Arc::new(item);
            snapshot.generation += 1;
            handle.publish_delta_snapshot_for_test(snapshot);
            runtime.refresh();
            preparation::drain_fixture(runtime);
            assert!(runtime.expanded.contains("live-thought"));
            continue;
        }
        if step_index == 3 {
            break;
        }
        let pointer = iced::Point::new(36.0, 16.0);
        let mut messages = Vec::new();
        click(
            &mut element,
            &mut tree,
            Layout::new(&node),
            &renderer,
            iced::mouse::Cursor::Available(pointer),
            &viewport,
            &mut messages,
        );
        let toggle = messages
            .into_iter()
            .find_map(|message| match message {
                Message::ChatUi(Action::Toggle(actual, id)) if actual == target => Some(id),
                _ => None,
            })
            .expect("the native reasoning button emits a disclosure action");
        drop(app.handle_chat_ui(Action::Toggle(target, toggle)));
        assert_eq!(
            chat_runtime(&app, target.card)
                .expanded
                .contains("live-thought"),
            !expanded,
            "published Toggle must update the mounted runtime"
        );
    }
}

#[test]
fn reasoning_disclosure_preserves_keyboard_focus_across_retained_toggles() {
    use iced::advanced::{
        Layout, Shell, clipboard, layout,
        widget::{Operation, Tree, operation},
    };
    #[derive(Default)]
    struct FocusDisclosure(bool);
    impl Operation for FocusDisclosure {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            _: Option<&widget::Id>,
            _: iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if !self.0 {
                state.focus();
                self.0 = true;
            } else {
                state.unfocus();
            }
        }
    }
    #[derive(Default)]
    struct Probe {
        focused: Option<bool>,
        prose: Vec<String>,
    }
    impl Operation for Probe {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            _: Option<&widget::Id>,
            _: iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            self.focused.get_or_insert_with(|| state.is_focused());
        }
        fn custom(
            &mut self,
            _: Option<&widget::Id>,
            bounds: iced::Rectangle,
            state: &mut dyn std::any::Any,
        ) {
            if bounds.width > 0.0
                && bounds.height > 0.0
                && let Some(prose) = state.downcast_ref::<selectable_prose::State>()
            {
                self.prose.push(prose.plain.to_string());
            }
        }
    }
    let item = chat::Item {
        id: "keyboard-thought".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Text {
            text: "Keyboard reasoning body".into(),
            thinking: true,
            phase: chat::Phase::Commentary,
        },
        at: None,
        started_at: None,
    };
    let (mut live, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
    Arc::make_mut(&mut live.snapshot).busy = true;
    let mut app = crate::app::tests::context_inspector_test_app(true);
    let target = mount_focused(&mut app, live);
    let renderer = crate::app::tests::headless_renderer();
    let view = |app: &Cagents| {
        let runtime = chat_runtime(app, target.card);
        let item = &runtime.snapshot.items[0];
        runtime.text_view(
            0,
            item,
            &runtime.cache[&item.id],
            turn::Slot::Thinking,
            design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT),
        )
    };
    let mut tree = Tree::new(view(&app).as_widget());
    let viewport = iced::Rectangle::with_size(iced::Size::new(600.0, 800.0));
    for (index, expanded) in [false, true, false].into_iter().enumerate() {
        let mut element = view(&app);
        tree.diff(element.as_widget_mut());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, viewport.size()),
        );
        if index == 0 {
            // Native keyboard focus is assigned once. The second Enter
            // must work through the same retained tree without refocusing.
            let focus = operated(
                &mut element,
                &mut tree,
                &node,
                &renderer,
                FocusDisclosure::default(),
            );
            assert!(focus.0, "the mounted disclosure is focusable");
        }
        let probe = operated(&mut element, &mut tree, &node, &renderer, Probe::default());
        assert_eq!(
            probe.focused,
            Some(true),
            "disclosure focus survives diff at stage {index}"
        );
        assert_eq!(
            probe
                .prose
                .iter()
                .any(|text| text.contains("Keyboard reasoning body")),
            expanded
        );
        assert_eq!(
            chat_runtime(&app, target.card)
                .expanded
                .contains("keyboard-thought"),
            expanded
        );
        if index == 2 {
            break;
        }
        let enter = iced::Event::Keyboard(coded_key(
            keyboard::key::Named::Enter,
            keyboard::key::Code::Enter,
        ));
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &enter,
            Layout::new(&node),
            iced::mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        let mut toggles = messages.into_iter().filter_map(|message| match message {
            Message::ChatUi(Action::Toggle(actual, id)) if actual == target => Some(id),
            _ => None,
        });
        let id = toggles
            .next()
            .expect("Enter toggles the focused disclosure");
        assert_eq!(id.id, "keyboard-thought");
        assert!(toggles.next().is_none(), "one key emits one toggle");
        drop(app.handle_chat_ui(Action::Toggle(target, id)));
        assert_eq!(
            chat_runtime(&app, target.card)
                .expanded
                .contains("keyboard-thought"),
            !expanded
        );
    }
}

/// A tool call's title is read from its input once, when the call
/// changes. Drawing its row, open or closed, and regrouping the
/// transcript read the kept title, so a large refused write costs
/// nothing per frame and still names its file.
#[test]
fn drawing_and_regrouping_a_tool_row_do_not_read_its_input_again() {
    use iced::advanced::Layout;
    use iced_accessibility::accesskit::Role;
    let item = chat::Item {
        id: "write".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Tool {
            name: "Write".into(),
            input: serde_json::json!({
                "content": "x".repeat(2 * 1024 * 1024),
                "file_path": "docs/large-report.md",
            })
            .to_string(),
            output: "The user doesn't want to proceed with this tool use.".into(),
            status: chat::ToolStatus::Denied,
        },
        started_at: None,
        at: None,
    };
    let (mut runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
    assert_eq!(
        runtime.turns[0].summary,
        "Tried to write docs/large-report.md"
    );
    let reads = || crate::app::chat_ui::tool_title::READS.with(std::cell::Cell::get);
    let before = reads();
    let name = "Tried to write docs/large-report.md · denied";
    for open in [false, true, false] {
        if open {
            runtime.expanded.edit().insert(item.id.clone());
        } else {
            runtime.expanded.edit().remove(&item.id);
        }
        let mut element = runtime.step_header(&item, &runtime.cache[&item.id], open);
        let renderer = crate::app::tests::headless_renderer();
        let (tree, node) = laid_out(&mut element, &renderer, iced::Size::new(520.0, 1000.0));
        let accessible = element.as_widget().a11y_nodes(
            Layout::new(&node),
            &tree,
            iced::mouse::Cursor::Unavailable,
        );
        assert!(
            a11y_nodes(&accessible)
                .any(|node| node.node().role() == Role::Button
                    && node.node().label() == Some(name)),
            "the row names the file it tried to write ({name})"
        );
    }
    let turns = turn::group(
        &runtime.snapshot.items,
        &runtime.asked_after,
        crate::app::chat_ui::Presentations(&runtime.cache),
    );
    assert_eq!(turns[0].summary, runtime.turns[0].summary);
    // Opening the row forms its presentation again, from the same call.
    let shown = runtime.snapshot.items[0].clone();
    let previous = runtime.cache.edit().remove(&item.id);
    let reopened = CachedItem::updated(
        &shown.content,
        runtime.syntax_theme,
        previous,
        true,
        false,
        None,
    );
    assert_eq!(
        reopened
            .title_of(&shown)
            .map(|title| title.line())
            .as_deref(),
        Some("Tried to write docs/large-report.md")
    );
    assert_eq!(
        reads(),
        before,
        "the input was read again after it was titled"
    );
}

/// A group of one long shell script keeps its strip on one line in a
/// narrow pane, and its duration stays in view rather than being pushed
/// past the edge by the wrapped command.
#[test]
fn a_one_command_strip_stays_on_one_line_with_its_duration_in_view() {
    use iced::advanced::{Layout, layout, widget::Tree};
    let script = format!(
        "cd ~/.local/share/cagents/accounts/claude/{}/projects/; f=transcript.jsonl; \
             echo \"### USER PROMPTS\"; jq -r 'select(.type==\"user\") | .message' $f | head",
        "0123456789abcdef".repeat(4)
    );
    let item = chat::Item {
        id: "script".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Command {
            label: String::new(),
            command: script,
            working_directory: "/project".into(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: Some(1_200),
            output: String::new(),
        },
        started_at: Some(1_000),
        at: Some(2_200),
    };
    let (runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
    let turn = &runtime.turns[0];
    // The leading `cd` is taken off: the row names what ran there.
    assert!(
        turn.summary.starts_with("Ran f=transcript.jsonl;"),
        "{}",
        turn.summary
    );
    let renderer = crate::app::tests::headless_renderer();
    let one_line = {
        let mut short = turn.clone();
        short.summary = "Ran ls".into();
        let mut element = runtime.step_strip(&short, |_| Vec::new());
        let mut tree = Tree::new(element.as_widget());
        element
            .as_widget_mut()
            .layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(320.0, 1000.0)),
            )
            .size()
            .height
    };
    for width in [200.0, 320.0, 960.0] {
        let mut element = runtime.step_strip(turn, |_| Vec::new());
        let (_, node) = laid_out(&mut element, &renderer, iced::Size::new(width, 1000.0));
        assert_eq!(node.size().height, one_line, "one row at width {width}");
        assert_eq!(node.size().width, width, "the whole row is clickable");
        let line = Layout::new(&node)
            .children()
            .next()
            .and_then(|button| button.children().next())
            .expect("the strip's header row");
        let cells: Vec<_> = line.children().map(|cell| cell.bounds()).collect();
        assert_eq!(cells.len(), 4, "kind, preview, elapsed time, chevron");
        let [icon, summary, duration, chevron] = cells.as_slice() else {
            unreachable!();
        };
        assert!(icon.x + icon.width < summary.x);
        assert!(summary.width > 0.0, "the preview keeps visible space");
        assert!(summary.x + summary.width < duration.x);
        assert!(duration.width > 0.0);
        assert!(duration.x + duration.width < chevron.x);
        assert!(chevron.x + chevron.width <= width);
        assert!(
            (width - chevron.x - chevron.width - step::GAP_S).abs() < 1.0,
            "the chevron stays at the trailing control inset"
        );
    }
}

#[test]
fn rendered_exact_tool_targets_keep_verb_prefixed_names() {
    use iced::advanced::Layout;
    use iced_accessibility::accesskit::Role;
    for (operation, target, name) in [
        (
            chat::CommandAction::Read,
            "Read λ notes.md",
            "Read Read λ notes.md",
        ),
        (
            chat::CommandAction::Search,
            "Search TODO",
            "Searched Search TODO",
        ),
        (chat::CommandAction::List, "List *.rs", "Listed List *.rs"),
    ] {
        let item = chat::Item {
            id: "exact".into(),
            role: chat::Role::Assistant,
            content: ItemContent::Command {
                label: target.into(),
                command: target.into(),
                working_directory: "/project".into(),
                action: operation,
                status: chat::ToolStatus::Succeeded,
                exit_code: None,
                duration_ms: None,
                output: "result".into(),
            },
            started_at: None,
            at: None,
        };
        let (mut runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
        assert_eq!(turn::step_label(&item.content), target);
        assert_eq!(runtime.turns[0].summary, name);
        for open in [false, true] {
            if open {
                runtime.expanded.edit().insert(item.id.clone());
            } else {
                runtime.expanded.edit().remove(&item.id);
            }
            let mut element = runtime.step_view(
                &item,
                &runtime.cache[&item.id],
                design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT),
            );
            let renderer = crate::app::tests::headless_renderer();
            let (mut tree, node) =
                laid_out(&mut element, &renderer, iced::Size::new(520.0, 1000.0));
            let accessible = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                iced::mouse::Cursor::Unavailable,
            );
            let nodes: Vec<_> = a11y_nodes(&accessible).collect();
            // Then what its trailing mark says.
            let named = format!("{name} · finished");
            assert!(
                nodes.iter().any(|node| node.node().role() == Role::Button
                    && node.node().label() == Some(named.as_str())),
                "row action must name its exact target"
            );
            // RichText has no separate accessible leaf in this pinned
            // widget graph; the mounted row's exact name carries its
            // target, while the preview cache preserves the drawn bytes.
            let row = nodes
                .iter()
                .find(|node| node.node().label() == Some(named.as_str()))
                .unwrap()
                .id()
                .clone();
            let copy = nodes
                .iter()
                .find(|node| node.node().label() == Some("Copy this message"))
                .map(|node| node.id().clone());
            assert_eq!(
                copy.is_some(),
                open,
                "copy remains available in the expanded detail"
            );
            use iced_accessibility::{
                A11yId,
                accesskit::{Action as A11yAction, ActionRequest, TreeId},
            };
            let event = |id: A11yId, action| {
                let A11yId::Widget(widget) = id.clone() else {
                    panic!("widget identity required")
                };
                iced::Event::A11y(
                    widget,
                    ActionRequest {
                        action,
                        target_tree: TreeId::ROOT,
                        target_node: id.into(),
                        data: None,
                    },
                )
            };
            let mut dispatch = |event: iced::Event| {
                let mut messages = Vec::new();
                element.as_widget_mut().update(
                    &mut tree,
                    &event,
                    Layout::new(&node),
                    iced::mouse::Cursor::Unavailable,
                    &renderer,
                    &mut iced::advanced::clipboard::Null,
                    &mut iced::advanced::Shell::new(&mut messages),
                    &iced::Rectangle::with_size(iced::Size::new(520.0, 1000.0)),
                );
                messages
            };
            let unknown = A11yId::from(iced::advanced::widget::Id::unique());
            assert!(dispatch(event(unknown.clone(), A11yAction::Click)).is_empty());
            assert!(dispatch(event(unknown, A11yAction::Focus)).is_empty());
            let mut mismatched = event(row.clone(), A11yAction::Click);
            if let iced::Event::A11y(_, request) = &mut mismatched {
                request.target_node = copy
                    .clone()
                    .unwrap_or_else(|| A11yId::from(iced::advanced::widget::Id::unique()))
                    .into();
            }
            assert!(dispatch(mismatched).is_empty());
            let mut wrong_tree = event(row.clone(), A11yAction::Click);
            if let iced::Event::A11y(_, request) = &mut wrong_tree {
                request.target_tree = TreeId(uuid::Uuid::new_v4());
            }
            assert!(dispatch(wrong_tree).is_empty());
            let toggled = dispatch(event(row.clone(), A11yAction::Click));
            assert_eq!(toggled.len(), 1);
            assert!(
                matches!(&toggled[0], Message::ChatUi(Action::Toggle(actual, row))
                if *actual == runtime.target && row.id == item.id)
            );
            let Some(copy) = copy else {
                continue;
            };
            let copied = dispatch(event(copy.clone(), A11yAction::Click));
            assert_eq!(copied.len(), 1);
            assert!(match &copied[0] {
                Message::ChatUi(Action::Copy(actual, row, CopyPart::Text)) =>
                    *actual == runtime.target && row.id == item.id,
                Message::ChatUi(Action::CopyMessage(actual, row, _)) =>
                    *actual == runtime.target && row.id == item.id,
                _ => false,
            });
            assert!(dispatch(event(copy.clone(), A11yAction::Focus)).is_empty());
            // Keep the actual widget state mounted through diff. AT focus
            // makes the hover control keyboard-visible without a pointer.
            tree.diff(element.as_widget_mut());
            let enter = iced::Event::Keyboard(coded_key(
                keyboard::key::Named::Enter,
                keyboard::key::Code::Enter,
            ));
            let mut dispatch = |event: iced::Event| {
                let mut messages = Vec::new();
                element.as_widget_mut().update(
                    &mut tree,
                    &event,
                    Layout::new(&node),
                    iced::mouse::Cursor::Unavailable,
                    &renderer,
                    &mut iced::advanced::clipboard::Null,
                    &mut iced::advanced::Shell::new(&mut messages),
                    &iced::Rectangle::with_size(iced::Size::new(520.0, 1000.0)),
                );
                messages
            };
            assert!(dispatch(event(row, A11yAction::Blur)).is_empty());
            let copied = dispatch(enter.clone());
            assert_eq!(copied.len(), 1);
            assert!(match &copied[0] {
                Message::ChatUi(Action::Copy(actual, row, CopyPart::Text)) =>
                    *actual == runtime.target && row.id == item.id,
                Message::ChatUi(Action::CopyMessage(actual, row, _)) =>
                    *actual == runtime.target && row.id == item.id,
                _ => false,
            });
            assert!(dispatch(event(copy, A11yAction::Blur)).is_empty());
            assert!(
                dispatch(enter).is_empty(),
                "cleared hidden Copy focus must not consume Enter"
            );
        }
    }
}

#[test]
fn a_stop_marker_is_one_quiet_row_with_nothing_to_open() {
    use iced::advanced::Layout;
    use iced_accessibility::accesskit::Role;
    let item = chat::Item {
        at: Some(10),
        ..chat::stopped_notice("turn:stopped".into())
    };
    let (mut runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
    let renderer = crate::app::tests::headless_renderer();
    let revision = |runtime: &Runtime| {
        use std::hash::Hasher;
        let mut hash = crate::fingerprint::hasher();
        runtime.hash_turn_item(0, runtime.cache.get(&item.id), None, &mut hash);
        hash.finish()
    };
    let idle_revision = revision(&runtime);
    for (compacting, detail, caption) in [
        (false, "", "This turn was stopped"),
        (true, "Claude is compacting", "An earlier turn was stopped"),
        (true, chat::TURN_STOPPING, "An earlier turn was stopped"),
    ] {
        let snapshot = Arc::make_mut(&mut runtime.snapshot);
        snapshot.busy = compacting;
        snapshot.compacting = compacting;
        snapshot.detail = detail.into();
        assert_eq!(revision(&runtime) != idle_revision, compacting);
        let mut element = runtime.step_view(
            &item,
            &runtime.cache[&item.id],
            design::markdown_settings(&cosmic::theme::active(), design::TEXT_PROSE),
        );
        let (tree, node) = laid_out(&mut element, &renderer, iced::Size::new(520.0, 1000.0));
        let accessible = element.as_widget().a11y_nodes(
            Layout::new(&node),
            &tree,
            iced::mouse::Cursor::Unavailable,
        );
        let labels: Vec<_> = a11y_nodes(&accessible)
            .filter_map(|node| node.node().label().map(|label| (node.node().role(), label)))
            .collect();
        assert!(
            labels.iter().any(|(_, label)| *label == caption),
            "the marker says which turn stopped: {labels:?}"
        );
        assert!(
            labels
                .iter()
                .all(|(role, label)| *role != Role::Button && !label.contains("0s")),
            "a stop has nothing to disclose and no time of its own: {labels:?}"
        );
    }
}

/// A stop says who made it: the person only where they did, here, and
/// otherwise the agent that asked or cagents. One no one is known to have
/// made says only that the turn stopped.
#[test]
fn a_stop_marker_names_who_stopped_the_turn() {
    let unattributed = chat::stopped_notice("turn:stopped".into());
    let (mut runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&unattributed));
    for (cause, now, earlier) in [
        (None, "This turn was stopped", "An earlier turn was stopped"),
        (
            Some(chat::StopCause::Person),
            "You stopped this turn",
            "You stopped an earlier turn",
        ),
        (
            Some(chat::StopCause::agent("astra-coordinator")),
            "astra-coordinator stopped this turn",
            "astra-coordinator stopped an earlier turn",
        ),
        (
            Some(chat::StopCause::Cagents),
            "cagents stopped this turn",
            "cagents stopped an earlier turn",
        ),
    ] {
        let mut item = unattributed.clone();
        if let Some(cause) = &cause {
            assert!(chat::attribute_stop(&mut item, cause));
        }
        for (compacting, caption) in [(false, now), (true, earlier)] {
            let snapshot = Arc::make_mut(&mut runtime.snapshot);
            snapshot.busy = compacting;
            snapshot.compacting = compacting;
            assert_eq!(
                runtime.stopped_turn_caption(&item).as_deref(),
                Some(caption),
                "{cause:?}"
            );
        }
    }
}

/// A turn cagents ended, or that made way for a Send now, never reads as the
/// person's own stop.
#[test]
fn a_stop_marker_says_when_cagents_ended_the_turn() {
    let mut item = chat::stopped_notice("turn:stopped".into());
    let (mut runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
    for (notice, earlier) in [
        (
            chat::STOPPED_BY_UPDATE_NOTICE,
            "cagents stopped an earlier turn to update",
        ),
        (chat::CUT_OFF_NOTICE, "An earlier turn was cut off"),
        // It says which reply, so it holds whatever has started since.
        (chat::CUT_SHORT_NOTICE, chat::CUT_SHORT_NOTICE),
    ] {
        assert!(chat::explain_stop(&mut item, notice));
        for (compacting, caption) in [(false, notice), (true, earlier)] {
            let snapshot = Arc::make_mut(&mut runtime.snapshot);
            snapshot.busy = compacting;
            snapshot.compacting = compacting;
            assert_eq!(
                runtime.stopped_turn_caption(&item).as_deref(),
                Some(caption)
            );
        }
    }
}

#[test]
fn transcript_viewport_reaches_pane_edges_with_inset_inside_content() {
    use iced::advanced::widget::{Operation, operation};
    struct Probe {
        id: widget::Id,
        find: widget::Id,
        viewport: Option<iced::Rectangle>,
        field: Option<iced::Rectangle>,
    }
    impl Operation for Probe {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: iced::Rectangle,
            _: &mut dyn operation::Focusable,
        ) {
            if id == Some(&self.find) {
                self.field = Some(bounds);
            }
        }
        fn text_input(
            &mut self,
            id: Option<&widget::Id>,
            bounds: iced::Rectangle,
            _: &mut dyn operation::TextInput,
        ) {
            if id == Some(&self.find) {
                self.field = Some(bounds);
            }
        }
        fn scrollable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: iced::Rectangle,
            _: iced::Rectangle,
            _: iced::Vector,
            _: &mut dyn operation::Scrollable,
        ) {
            if id == Some(&self.id) {
                self.viewport = Some(bounds);
            }
        }
    }
    let items = frame_cost::transcript(1);
    let (mut runtime, _handle) = frame_cost::live_runtime(&items);
    // Controls around the transcript keep the reading column.
    runtime.find = Some("answer".into());
    let renderer = crate::app::tests::headless_renderer();
    // Narrower and wider than the reading column, as a split or a
    // maximized pane.
    for width in [600.0_f32, 1440.0] {
        let mut element = view_at(&runtime, width.min(super::super::layout::READING_COLUMN));
        let (mut tree, node) = laid_out(&mut element, &renderer, iced::Size::new(width, 700.0));
        let probe = operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            Probe {
                id: card_control_id(runtime.target.card, "chat-transcript"),
                find: card_control_id(runtime.target.card, "chat-find"),
                viewport: None,
                field: None,
            },
        );
        let bounds = probe.viewport.expect("transcript viewport");
        assert_eq!(bounds.x, 0.0, "width {width}");
        assert_eq!(bounds.width, width, "width {width}");
        let column = width.min(super::super::layout::READING_COLUMN);
        let field = probe.field.expect("find field");
        assert_eq!(
            field.x,
            (width - column) / 2.0 + step::GAP_M,
            "width {width}"
        );
        assert!(
            field.x + field.width <= (width + column) / 2.0 - step::GAP_M,
            "width {width}"
        );
    }
}

#[test]
fn footer_picker_rows_center_single_lines_and_subtitled_blocks() {
    use iced::advanced::layout;

    fn leaves(node: &layout::Node, origin: iced::Point, out: &mut Vec<iced::Rectangle>) {
        let bounds = node.bounds() + iced::Vector::new(origin.x, origin.y);
        if node.children().is_empty() {
            out.push(bounds);
        }
        for child in node.children() {
            leaves(child, bounds.position(), out);
        }
    }

    let renderer = crate::app::tests::headless_renderer();
    let two_line_height = design::LINE_BODY
        + space::XXS
        + design::LINE_OPTION_DESCRIPTION
        + 2.0 * (space::XS + space::XXS);
    for (detail, height, text_lines) in [
        (None, design::DENSE_ROW_HEIGHT, 1),
        (Some("model-id"), two_line_height, 2),
    ] {
        let mut row = picker_choice_row(
            "High".into(),
            detail.map(Cow::Borrowed),
            None,
            false,
            "High".into(),
            widget::Id::unique(),
            true,
            Message::RunCommand(crate::workspace_widget::GlobalShortcut::ChatModel),
        );
        let width = 280.0;
        let (_, node) = laid_out(&mut row, &renderer, iced::Size::new(width, 200.0));
        assert_eq!(node.size().height, height);
        let mut parts = Vec::new();
        leaves(&node, iced::Point::ORIGIN, &mut parts);
        // The current choice is checked at the row's end, as every picker
        // marks its choice.
        let icon = parts
            .iter()
            .find(|part| {
                part.width == f32::from(design::LEADING_ICON_SIZE)
                    && part.height == f32::from(design::LEADING_ICON_SIZE)
            })
            .expect("selected check mark");
        assert_eq!(icon.x + icon.width, width - design::POPOVER_ROW_INSET_X);
        assert!((icon.center_y() - height / 2.0).abs() <= 0.5);
        let text: Vec<_> = parts
            .iter()
            .filter(|part| part.x + part.width <= icon.x)
            .collect();
        assert_eq!(text.len(), text_lines);
        assert!(
            text.iter()
                .all(|part| part.x == design::POPOVER_ROW_INSET_X)
        );
        let top = text.iter().map(|part| part.y).fold(f32::INFINITY, f32::min);
        let bottom = text
            .iter()
            .map(|part| part.y + part.height)
            .fold(0.0_f32, f32::max);
        assert!(((top + bottom) / 2.0 - icon.center_y()).abs() <= 0.5);
    }
}

#[test]
fn footer_model_picker_bounds_reasoning_with_and_without_fast_mode() {
    use iced::advanced::widget::{Operation, operation::Focusable};
    struct Choices {
        ids: Vec<widget::Id>,
        bounds: Vec<(widget::Id, iced::Rectangle)>,
    }
    impl Operation for Choices {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: iced::Rectangle,
            _: &mut dyn Focusable,
        ) {
            if let Some(id) = id.filter(|id| self.ids.contains(id)) {
                self.bounds.push((id.clone(), bounds));
            }
        }
    }
    let renderer = crate::app::tests::headless_renderer();
    for fast in [false, true] {
        for width in [900.0, 1500.0] {
            let (mut runtime, _handle) = furnished_runtime();
            runtime.model_picker = Some(ModelPicker::default());
            let snapshot = Arc::make_mut(&mut runtime.snapshot);
            snapshot.fast_mode = fast.then_some(chat::FastMode {
                state: chat::FastModeState::Off,
                disabled_reason: Some("preference".into()),
            });
            snapshot.models.push(model("Plain model", "Plain model"));
            let efforts: Vec<_> = std::iter::once(card_control_id(
                runtime.target.card,
                "chat-reasoning-choice-default",
            ))
            .chain((0..3).map(|index| {
                card_control_id(
                    runtime.target.card,
                    &format!("chat-reasoning-choice-{index}"),
                )
            }))
            .collect();
            let selected = card_control_id(
                runtime.target.card,
                &format!(
                    "chat-model-choice-Claude-named-{}",
                    runtime.snapshot.selected_model.as_deref().unwrap()
                ),
            );
            let plain = card_control_id(
                runtime.target.card,
                "chat-model-choice-Claude-named-Plain model",
            );
            let mut menu = runtime
                .model_search(Vec::new(), None)
                .expect("open model picker");
            let (mut tree, node) = laid_out(&mut menu, &renderer, iced::Size::new(width, 900.0));
            // A single-provider started conversation omits the provider rail
            // and renders at the list's own width plus the inner inset.
            assert_eq!(
                node.size().width,
                crate::ui_controls::popover_parts_width(design::MODEL_POPUP_WIDTH, PICKER_INSET)
                    - 2.0 * design::BORDER_WIDTH
            );
            let choices = operated(
                &mut menu,
                &mut tree,
                &node,
                &renderer,
                Choices {
                    ids: efforts
                        .iter()
                        .cloned()
                        .chain([selected.clone(), plain.clone()])
                        .collect(),
                    bounds: Vec::new(),
                },
            );
            assert_eq!(
                choices.bounds.len(),
                6,
                "all advertised choices remain mounted"
            );
            let bounds = |id: &widget::Id| {
                choices
                    .bounds
                    .iter()
                    .find(|(found, _)| found == id)
                    .unwrap()
                    .1
            };
            let model = bounds(&selected);
            assert_eq!(
                model.height,
                design::DENSE_ROW_HEIGHT,
                "redundant slugs like claude-sonnet-4-5 under Claude Sonnet 4.5 stay single-line"
            );
            assert_eq!(
                bounds(&plain).height,
                design::DENSE_ROW_HEIGHT,
                "models without subtitles are single-line rows"
            );
            // The effort is one row of segments inside the list's edges.
            let first = bounds(&efforts[0]);
            let last = bounds(efforts.last().unwrap());
            assert!(first.x >= model.x, "{first:?} starts inside {model:?}");
            assert!(
                last.x + last.width <= model.x + model.width,
                "{last:?} ends inside {model:?}"
            );
            assert!(
                first.y > model.y + model.height,
                "the effort follows the list"
            );
            for pair in efforts.windows(2) {
                let previous = bounds(&pair[0]);
                let next = bounds(&pair[1]);
                assert_eq!(
                    (previous.y, previous.height),
                    (next.y, next.height),
                    "segments share one row"
                );
                assert!(
                    ((previous.x + previous.width + space::XXS) - next.x).abs() < 0.01,
                    "segments are spaced by space::XXS"
                );
                assert!(next.width > 0.0);
            }
        }
    }
}

#[test]
fn narrow_footer_model_picker_contains_model_and_reasoning_choices() {
    use iced::advanced::{
        clipboard,
        widget::{Operation, operation::Focusable},
    };
    use iced::runtime::{UserInterface, user_interface::Cache};

    fn click(
        app: &Cagents,
        target: Target,
        cache: Cache,
        renderer: &mut cosmic::Renderer,
        role: &str,
    ) -> (Cache, Vec<Message>) {
        let Some(CardRuntime::Chat(runtime)) = app.cards.get(&target.card) else {
            panic!("chat");
        };
        let view = view_with(runtime, &app.settings.keyboard_shortcuts, 450.0);
        let mut ui = UserInterface::build(view, iced::Size::new(450.0, 700.0), cache, renderer);
        struct Bounds {
            id: widget::Id,
            rect: Option<iced::Rectangle>,
            focused: bool,
        }
        impl Operation for Bounds {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn focusable(
                &mut self,
                id: Option<&widget::Id>,
                bounds: iced::Rectangle,
                state: &mut dyn Focusable,
            ) {
                if id == Some(&self.id) {
                    self.rect = Some(bounds);
                    self.focused = state.is_focused();
                }
            }
        }
        let mut bounds = Bounds {
            id: card_control_id(target.card, role),
            rect: None,
            focused: false,
        };
        // Unlike a11y_nodes in pinned COSMIC, operate also traverses the
        // actual nested overlay layouts and their live focusable controls.
        ui.operate(renderer, &mut bounds);
        let rect = bounds
            .rect
            .unwrap_or_else(|| panic!("missing mounted control {role}"));
        let pointer = iced::Point::new(rect.center_x(), rect.center_y());
        let keyboard = role.starts_with("chat-reasoning-choice-");
        let events = if keyboard {
            ui.operate(
                renderer,
                &mut iced::advanced::widget::operation::focusable::focus::<()>(card_control_id(
                    target.card,
                    "chat-model-search",
                )),
            );
            // Traverse from the search, as Tab does in the native menu.
            // A direct focus of the effort would miss unreachable rows.
            for _ in 0..16 {
                let mut next: Box<dyn Operation> =
                    Box::new(iced::advanced::widget::operation::focusable::focus_next::<()>());
                loop {
                    ui.operate(renderer, next.as_mut());
                    match next.finish() {
                        iced::advanced::widget::operation::Outcome::Chain(chained) => {
                            next = chained
                        }
                        _ => break,
                    }
                }
                ui.operate(renderer, &mut bounds);
                if bounds.focused {
                    break;
                }
            }
            assert!(
                bounds.focused,
                "reasoning must be reachable from the model search with Tab"
            );
            vec![iced::Event::Keyboard(coded_key(
                keyboard::key::Named::Enter,
                keyboard::key::Code::Enter,
            ))]
        } else {
            vec![
                iced::Event::Mouse(iced::mouse::Event::CursorMoved { position: pointer }),
                iced::Event::Mouse(iced::mouse::Event::ButtonPressed(iced::mouse::Button::Left)),
                iced::Event::Mouse(iced::mouse::Event::ButtonReleased(
                    iced::mouse::Button::Left,
                )),
            ]
        };
        let mut messages = Vec::new();
        ui.update(
            &events,
            if keyboard {
                iced::mouse::Cursor::Unavailable
            } else {
                iced::mouse::Cursor::Available(pointer)
            },
            renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        (ui.into_cache(), messages)
    }
    fn apply(app: &mut Cagents, messages: Vec<Message>) {
        for message in messages {
            drop(app.update(message));
        }
    }

    let (mut live, _handle) = frame_cost::live_runtime(&frame_cost::transcript(1));
    let mut app = crate::app::tests::context_inspector_test_app(true);
    let mut target = live.target;
    target.card = app.workspace.focused().unwrap();
    live.target = target;
    let snapshot = Arc::make_mut(&mut live.snapshot);
    snapshot.capabilities.model_selection = true;
    snapshot.capabilities.reasoning_selection = true;
    snapshot.models = vec![
        chat::Model {
            id: "model-a".into(),
            label: "Fixture model A".into(),
            reasoning: vec!["low".into(), "high".into()],
        },
        model("model-b", "Fixture model B"),
    ];
    snapshot.selected_model = Some("model-a".into());
    snapshot.reasoning = Some("low".into());
    app.card_state_mut(target.card).unwrap().kind = CardKind::Chat(live.session.clone());
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(live)));
    let mut renderer = crate::app::tests::headless_renderer();
    let mut cache = Cache::new();
    // Both choices are reached through the model picker in the footer.
    for reasoning in [false, true] {
        let (next, messages) = click(&app, target, cache, &mut renderer, "chat-model-picker");
        cache = next;
        apply(&mut app, messages);
        let label = if !reasoning {
            "chat-model-choice-Claude-named-model-b"
        } else {
            "chat-reasoning-choice-1"
        };
        let (next, messages) = click(&app, target, cache, &mut renderer, label);
        cache = next;
        assert!(
            messages.iter().any(|message| match message {
                Message::ChatUi(Action::Model(actual, id)) => *actual == target && id == "model-b",
                Message::ChatUi(Action::Reasoning(actual, id, effort)) =>
                    *actual == target && id == "model-a" && effort.as_deref() == Some("high"),
                _ => false,
            }),
            "picker must publish its selection"
        );
        drop(app.update(action(Action::ModelPicker(target, false))));
    }
    let (next, messages) = click(&app, target, cache, &mut renderer, "chat-model-picker");
    cache = next;
    apply(&mut app, messages);
    let (next, messages) = click(
        &app,
        target,
        cache,
        &mut renderer,
        "chat-reasoning-choice-default",
    );
    cache = next;
    assert!(messages.iter().any(|message| matches!(message,
        Message::ChatUi(Action::Reasoning(actual, id, None)) if *actual == target && id == "model-a")));
    drop(app.update(action(Action::ModelPicker(target, false))));
    // The keyboard command opens the model popup over its visible anchor.
    drop(app.open_chat_control(crate::workspace_widget::GlobalShortcut::ChatModel));
    let (_, messages) = click(
        &app,
        target,
        cache,
        &mut renderer,
        "chat-model-choice-Claude-named-model-b",
    );
    assert!(messages.iter().any(|message| matches!(message,
        Message::ChatUi(Action::Model(actual, id)) if *actual == target && id == "model-b")));
}

/// Where the controls named `roles`, the footer, and the footer's text
/// land when `runtime` is drawn `width` wide.
pub(super) struct Laid {
    footer: iced::Rectangle,
    pub(super) controls: HashMap<String, iced::Rectangle>,
    footer_text: Vec<String>,
    /// Every text the view draws.
    pub(super) text: Vec<String>,
    /// Every text the view draws, with where it lands.
    pub(super) placed_text: Vec<(iced::Rectangle, String)>,
    /// What assistive technology is told inside the footer.
    footer_names: Vec<String>,
    /// How each of `footer_names` that has a description is described.
    footer_descriptions: HashMap<String, String>,
    /// Where each of `footer_names` is drawn.
    footer_name_bounds: Vec<iced::Rectangle>,
    /// The far edge of whatever the footer draws, text or named glyph.
    footer_drawn_right: f32,
}

pub(super) fn lay_out(
    runtime: &Runtime,
    width: f32,
    accounts: Option<ChatAccounts>,
    roles: &[&str],
) -> Laid {
    lay_out_with_status_bar(
        runtime,
        width,
        Place::default(),
        crate::settings::ComposerStatusBar::default(),
        accounts,
        roles,
    )
}

fn lay_out_with_status_bar(
    runtime: &Runtime,
    width: f32,
    place: Place,
    status_bar: crate::settings::ComposerStatusBar,
    accounts: Option<ChatAccounts>,
    roles: &[&str],
) -> Laid {
    lay_out_in_transition(runtime, false, width, place, status_bar, accounts, roles)
}

/// [`lay_out_with_status_bar`], while the session connects or switches where
/// `transitioning`.
fn lay_out_in_transition(
    runtime: &Runtime,
    transitioning: bool,
    width: f32,
    place: Place,
    status_bar: crate::settings::ComposerStatusBar,
    accounts: Option<ChatAccounts>,
    roles: &[&str],
) -> Laid {
    use iced::advanced::{
        Layout,
        widget::{Operation, operation::Focusable},
    };
    struct Probe {
        footer_id: widget::Id,
        footer: Option<iced::Rectangle>,
        ids: Vec<(String, widget::Id)>,
        controls: HashMap<String, iced::Rectangle>,
        text: Vec<(iced::Rectangle, String)>,
    }
    impl Operation for Probe {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn container(&mut self, id: Option<&widget::Id>, bounds: iced::Rectangle) {
            if id == Some(&self.footer_id) {
                self.footer = Some(bounds);
            }
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: iced::Rectangle,
            _: &mut dyn Focusable,
        ) {
            if let Some((role, _)) = self.ids.iter().find(|(_, known)| Some(known) == id) {
                self.controls.insert(role.clone(), bounds);
            }
        }
        fn text(&mut self, _: Option<&widget::Id>, bounds: iced::Rectangle, text: &str) {
            self.text.push((bounds, text.to_owned()));
        }
    }
    let renderer = crate::app::tests::headless_renderer();
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let mut element = runtime.view_with_resets(
        None,
        transitioning,
        true,
        crate::settings::default_context_usage_display(),
        status_bar,
        &shortcuts,
        width,
        f32::INFINITY,
        0.0,
        place,
        true,
        accounts,
        vec![],
        None,
        None,
        true,
        None,
        MissingCliAction::OpenAccounts,
        false,
        false,
        runtime.send_refusal(true).map(|(_, note)| note),
        true,
        None,
        Vec::new(),
        None,
        1.0,
        None,
    );
    let (mut tree, node) = laid_out(&mut element, &renderer, iced::Size::new(width, 700.0));
    let probe = operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        Probe {
            footer_id: card_control_id(runtime.target.card, "chat-footer"),
            footer: None,
            ids: roles
                .iter()
                .map(|role| {
                    (
                        (*role).to_owned(),
                        card_control_id(runtime.target.card, role),
                    )
                })
                .collect(),
            controls: HashMap::new(),
            text: Vec::new(),
        },
    );
    let footer = probe.footer.expect("footer mounted");
    let accessible =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, iced::mouse::Cursor::Unavailable);
    let named: Vec<(iced::Rectangle, String)> = a11y_nodes(&accessible)
        .filter_map(|node| {
            let node = node.node();
            let bounds = node.bounds()?;
            Some((
                iced::Rectangle::new(
                    iced::Point::new(bounds.x0 as f32, bounds.y0 as f32),
                    iced::Size::new(bounds.width() as f32, bounds.height() as f32),
                ),
                node.label()?.to_owned(),
            ))
        })
        .filter(|(bounds, _)| footer.contains(bounds.center()))
        .collect();
    let footer_descriptions = a11y_nodes(&accessible)
        .filter_map(|node| {
            let node = node.node();
            Some((node.label()?.to_owned(), node.description()?.to_owned()))
        })
        .filter(|(label, _)| named.iter().any(|(_, name)| name == label))
        .collect();
    let all_text = probe.text.iter().map(|(_, text)| text.clone()).collect();
    let placed_text = probe.text.clone();
    let text: Vec<(iced::Rectangle, String)> = probe
        .text
        .into_iter()
        .filter(|(bounds, _)| footer.contains(bounds.center()))
        .collect();
    Laid {
        footer,
        text: all_text,
        placed_text,
        controls: probe.controls,
        footer_drawn_right: text
            .iter()
            .chain(&named)
            .map(|(bounds, _)| bounds.x + bounds.width)
            .fold(f32::MIN, f32::max),
        footer_text: text.into_iter().map(|(_, text)| text).collect(),
        footer_name_bounds: named.iter().map(|(bounds, _)| *bounds).collect(),
        footer_descriptions,
        footer_names: named.into_iter().map(|(_, name)| name).collect(),
    }
}

/// A settled conversation with every footer control a provider offers.
pub(in crate::app::chat_ui) fn furnished_runtime() -> (Runtime, Arc<ClientHandle>) {
    let (mut runtime, handle) = frame_cost::live_runtime(&frame_cost::transcript(1));
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.capabilities.model_selection = true;
    snapshot.capabilities.reasoning_selection = true;
    snapshot.capabilities.steer = true;
    snapshot.capabilities.permission_modes =
        vec!["default".into(), "acceptEdits".into(), "plan".into()];
    snapshot.permission_mode = Some("acceptEdits".into());
    snapshot.models = vec![chat::Model {
        id: "claude-sonnet-4-5".into(),
        label: "Claude Sonnet 4.5".into(),
        reasoning: vec!["low".into(), "medium".into(), "high".into()],
    }];
    snapshot.selected_model = Some("claude-sonnet-4-5".into());
    snapshot.reasoning = Some("medium".into());
    snapshot.active_model = Some(chat::ActiveModel {
        aliases: Vec::new(),
        id: "claude-sonnet-4-5".into(),
        label: "Claude Sonnet 4.5".into(),
        reasoning: Some("medium".into()),
        default_reasoning: Some("medium".into()),
    });
    snapshot.usage.context_limit = 200_000;
    snapshot.usage.context_tokens = 84_000;
    snapshot.usage.cost_microusd = Some(1_234_567);
    snapshot.finished_at = Some(42);
    (runtime, handle)
}

fn fixture_accounts() -> ChatAccounts<'static> {
    ChatAccounts {
        current: "Synthetic account with a long name",
        gauge: None,
        choosable: true,
        choices: Default::default(),
        held: None,
        rerouted: None,
        movable: false,
        leaves: None,
    }
}

/// A draft says why it won't start on the reader's default only while Send
/// may choose its account: one that is a command starts on the account it
/// shows, and a started chat has its account already.
#[test]
fn a_draft_says_why_it_leaves_the_default_while_send_may_choose() {
    let (mut runtime, _handle) = furnished_runtime();
    let accounts = ChatAccounts {
        rerouted: Some("This account is out."),
        ..fixture_accounts()
    };
    assert_eq!(runtime.rerouted(&accounts), None);

    runtime.connection = Connection::Draft;
    Arc::make_mut(&mut runtime.snapshot).skills = vec![chat::Skill {
        name: "review".into(),
        description: String::new(),
        invocation: "/review".into(),
    }];
    for (draft, said) in [
        ("", accounts.rerouted),
        ("Fix the layout", accounts.rerouted),
        ("/review the layout", accounts.rerouted),
        ("/resume layout", None),
    ] {
        runtime.replace_draft(text_editor::Content::with_text(draft));
        assert_eq!(runtime.rerouted(&accounts), said, "{draft:?}");
    }
    assert_eq!(runtime.rerouted(&fixture_accounts()), None);
}

#[test]
fn composer_offers_one_submit_for_a_draft_and_stop_only_without_one() {
    let send = Trailing::Submit {
        mode: PromptMode::Send,
        alternate: None,
    };
    assert_eq!(
        composer_trailing(&[PromptMode::Send], false, false, false),
        []
    );
    assert_eq!(
        composer_trailing(&[PromptMode::Send], false, true, false),
        [send]
    );
    let working = [PromptMode::Steer, PromptMode::Queue];
    assert_eq!(
        composer_trailing(&working, true, false, false),
        [Trailing::Stop]
    );
    assert_eq!(
        composer_trailing(&working, true, true, false),
        [Trailing::Submit {
            mode: PromptMode::Steer,
            alternate: Some(PromptMode::Queue),
        }]
    );
}

/// Dictation writes into the draft while it listens, so Send can appear
/// mid-session. The microphone stays at the trailing edge whatever the draft
/// and the turn, so it never moves under a pointer about to press it; Stop,
/// shown only for an empty draft, sits just before it.
#[test]
fn composer_keeps_the_microphone_at_the_trailing_edge() {
    for modes in [
        &[PromptMode::Send][..],
        &[PromptMode::Steer, PromptMode::Queue][..],
    ] {
        for busy in [false, true] {
            for has_draft in [false, true] {
                let controls = composer_trailing(modes, busy, has_draft, true);
                assert_eq!(controls.last(), Some(&Trailing::Dictate));
                let stop = controls
                    .iter()
                    .rposition(|control| *control == Trailing::Stop);
                assert_eq!(
                    stop,
                    (busy && !has_draft).then(|| controls.len() - 2),
                    "Stop sits beside the microphone: {controls:?}"
                );
                let without = composer_trailing(modes, busy, has_draft, false);
                assert_eq!(controls[..controls.len() - 1], without[..]);
            }
        }
    }
}

/// A cancel that also stops background subagents waits for a second
/// press. Stop and the draft keep their place while it waits, so the
/// second press lands where the first did, and the line above the
/// composer says what that press stops. (A draft takes Stop's place with
/// Send; Escape still confirms then.)
#[test]
fn a_stop_waiting_for_confirmation_keeps_its_place_and_says_what_it_stops() {
    let roles = ["chat-stop", "chat-composer"];
    let (mut runtime, _handle) = furnished_runtime();
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.busy = true;
    snapshot.capabilities.interrupt_stops_background = true;
    for id in ["scout", "planner"] {
        snapshot.subagents.push(chat::Subagent {
            model: None,
            waiting: false,
            detail: String::new(),
            id: id.into(),
            kind: String::new(),
            description: String::new(),
            status: chat::ToolStatus::Running,
            background: true,
            items: Vec::new(),
        });
    }
    for width in [470.0_f32, 900.0] {
        let waiting = |runtime: &mut Runtime, armed: bool| {
            runtime.interrupt_armed = armed.then(Instant::now);
            lay_out(runtime, width, None, &roles)
        };
        let first = waiting(&mut runtime, false);
        let second = waiting(&mut runtime, true);
        assert_eq!(
            second.controls["chat-stop"], first.controls["chat-stop"],
            "Stop keeps its place at {width}"
        );
        assert_eq!(
            second.controls["chat-composer"].width, first.controls["chat-composer"].width,
            "the draft keeps its width at {width}"
        );
        let says = |laid: &Laid| {
            laid.text.iter().any(|text| {
                text == "Press Stop or Esc again to stop the turn and its 2 background subagents"
            })
        };
        assert!(!says(&first));
        assert!(says(&second), "{:?}", second.text);
    }
    // With a draft, Send stands where Stop was, so only Escape confirms.
    runtime.composer = text_editor::Content::with_text("Run the tests again").into();
    runtime.interrupt_armed = Some(Instant::now());
    let laid = lay_out(&runtime, 900.0, None, &roles);
    assert!(!laid.controls.contains_key("chat-stop"));
    assert!(
        laid.text.iter().any(|text| {
            text == "Press Esc again to stop the turn and its 2 background subagents"
        }),
        "{:?}",
        laid.text
    );
}

/// While a message is only on its way, there is no turn in view: the
/// composer invites a message rather than steering. Stop is offered while
/// the conversation reports working with nothing drafted, whether or not
/// its turn has begun.
#[test]
fn a_message_on_its_way_offers_no_turn_to_steer_and_stop_only_while_working() {
    let roles = ["chat-submit-0", "chat-stop", "chat-composer"];
    let (mut runtime, _handle) = furnished_runtime();
    let message = Command::Prompt {
        text: "Look at the logs".into(),
        attachments: Vec::new(),
        mode: PromptMode::Send,
    };
    let mut pending = commands::PendingCommand::new(1, &message);
    pending.outgoing = Some(commands::Outgoing::new(
        "Look at the logs".into(),
        Vec::new(),
        PromptMode::Send,
        &runtime.snapshot,
    ));
    let snapshot = runtime.snapshot.clone();
    assert!(runtime.commands.push(pending, message, &snapshot).is_some());
    assert!(runtime.turn_under_way());
    runtime.composer = text_editor::Content::with_text("Then fix them").into();
    let laid = lay_out(&runtime, 900.0, None, &roles);
    assert!(laid.controls.contains_key("chat-submit-0"));
    assert!(!laid.controls.contains_key("chat-stop"));
    assert_eq!(
        composer_placeholder(Some(PromptMode::Steer), false, false),
        "Message"
    );
    assert_eq!(
        composer_placeholder(Some(PromptMode::Steer), true, false),
        "Send while it works"
    );
    assert_eq!(
        composer_placeholder(Some(PromptMode::Queue), true, false),
        "Send when it's done"
    );
    assert_eq!(
        composer_placeholder(Some(PromptMode::Queue), true, true),
        "Send once it has stopped"
    );
    Arc::make_mut(&mut runtime.snapshot).busy = true;
    let laid = lay_out(&runtime, 900.0, None, &roles);
    assert!(
        !laid.controls.contains_key("chat-stop"),
        "the draft's Send stands in for Stop"
    );
    runtime.composer = text_editor::Content::new().into();
    let laid = lay_out(&runtime, 900.0, None, &roles);
    assert!(laid.controls.contains_key("chat-stop"));
}

#[test]
fn a_draft_shows_one_send_in_place_of_stop() {
    let roles = [
        "chat-submit-0",
        "chat-submit-1",
        "chat-stop",
        "chat-composer",
    ];
    for width in [470.0_f32, 900.0] {
        for busy in [false, true] {
            let (mut runtime, _handle) = furnished_runtime();
            Arc::make_mut(&mut runtime.snapshot).busy = busy;
            let empty = lay_out(&runtime, width, None, &roles);
            assert!(
                !empty.controls.contains_key("chat-submit-0"),
                "an empty draft has no Send at {width} (busy {busy})"
            );
            assert_eq!(empty.controls.contains_key("chat-stop"), busy);
            runtime.composer = text_editor::Content::with_text("Run the tests again").into();
            let typed = lay_out(&runtime, width, None, &roles);
            let send = typed.controls["chat-submit-0"];
            let editor = typed.controls["chat-composer"];
            assert!(send.x >= editor.x + editor.width, "Send follows the draft");
            assert!(
                !typed.controls.contains_key("chat-submit-1"),
                "a draft has one submit control at {width} (busy {busy})"
            );
            assert!(
                !typed.controls.contains_key("chat-stop"),
                "Stop gives way to Send once something is written at {width}"
            );
        }
    }
    // Attachments are something to send without any text.
    let (mut runtime, _handle) = furnished_runtime();
    runtime
        .attachments
        .push(chat::Attachment::file("/project/screenshot.png"));
    assert!(
        lay_out(&runtime, 470.0, None, &roles)
            .controls
            .contains_key("chat-submit-0")
    );
}

/// A mode that waits for the turn under way never reads as the one that turn
/// runs in.
#[test]
fn a_permission_mode_for_the_next_turn_says_so_in_the_footer() {
    let (mut runtime, _handle) = furnished_runtime();
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.busy = true;
    snapshot.next_permission_mode = Some("default".into());
    // A narrow footer cuts off the end, so what it leaves says it too.
    for width in [900.0, 320.0] {
        let laid = lay_out(&runtime, width, None, &["chat-permission-picker"]);
        let text = laid.footer_text.join(" | ");
        assert!(text.contains("Next turn: Ask before edits"), "{text}");
        let names = laid.footer_names.join(" | ");
        assert!(
            names.contains("Choose permissions, now Auto-accept edits, next turn Ask before edits"),
            "{names}"
        );
    }

    // One that the turn goes on as if it had reads as in force.
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    let modes = &mut snapshot.capabilities.permission_modes;
    modes.push("bypassPermissions".into());
    snapshot.next_permission_mode = Some("bypassPermissions".into());
    let laid = lay_out(&runtime, 900.0, None, &["chat-permission-picker"]);
    let text = laid.footer_text.join(" | ");
    assert!(
        text.contains("YOLO") && !text.contains("Next turn"),
        "{text}"
    );
    let names = laid.footer_names.join(" | ");
    assert!(names.contains("next turn YOLO"), "{names}");

    // A turn that never asks goes on without it.
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.permission_mode = Some("dontAsk".into());
    let laid = lay_out(&runtime, 900.0, None, &["chat-permission-picker"]);
    let text = laid.footer_text.join(" | ");
    assert!(text.contains("Next turn: YOLO"), "{text}");

    // With no turn left to wait for, it is the one that counts.
    Arc::make_mut(&mut runtime.snapshot).next_permission_mode = Some("default".into());
    Arc::make_mut(&mut runtime.snapshot).busy = false;
    let laid = lay_out(&runtime, 900.0, None, &["chat-permission-picker"]);
    let text = laid.footer_text.join(" | ");
    assert!(text.contains("Ask before edits"), "{text}");
    assert!(!text.contains("Next turn"), "{text}");
}

#[test]
fn narrow_footer_keeps_its_controls_on_one_line_without_an_overflow() {
    let roles = ["chat-model-picker", "chat-permission-picker"];
    for width in [280.0_f32, 320.0, 439.0, 440.0, 470.0, 599.0, 600.0, 900.0] {
        let (runtime, _handle) = furnished_runtime();
        let laid = lay_out(&runtime, width, Some(fixture_accounts()), &roles);
        let footer = laid.footer;
        let fit = FooterFit::for_width(width);
        assert!(
            laid.controls["chat-model-picker"].x < laid.controls["chat-permission-picker"].x,
            "model precedes permissions at {width}"
        );
        for role in roles {
            let control = laid
                .controls
                .get(role)
                .unwrap_or_else(|| panic!("{role} is in the footer at {width}"));
            assert!(
                control.x >= footer.x && control.x + control.width <= footer.x + footer.width,
                "{role} stays inside the footer at {width}: {control:?} in {footer:?}"
            );
        }
        let text = laid.footer_text.join(" | ");
        if fit != FooterFit::Wide {
            // The wide footer wraps a long place; a narrow one has no
            // place to wrap and keeps one line.
            assert!(
                footer.height <= design::PRIMARY_CONTROL_SIZE + step::GAP_M + 1.0,
                "footer wrapped at {width}: {footer:?}"
            );
            // The permission mode is cut, never squeezed out.
            assert!(
                laid.controls["chat-permission-picker"].width >= 64.0,
                "permission picker kept at {width}: {:?}",
                laid.controls["chat-permission-picker"]
            );
        }
        assert!(text.contains("Auto-accept edits"), "{text}");
        let roomy = fit != FooterFit::Tight;
        // A ring alone says nothing about whose allowance it is, so the
        // account is named down to a split pane.
        assert_eq!(text.contains("Synthetic account"), roomy, "{text}");
        assert!(text.contains("Claude Sonnet 4.5"), "{text}");
        assert_eq!(text.contains("42% used"), roomy, "{text}");
        // Dollar spend is hidden by default until the user enables Cost in the
        // composer status bar settings.
        assert!(!text.contains("$1.23"), "{text}");
        // The trailing group holds the footer's far edge at every width,
        // so model and spend never jump sides as the pane narrows.
        let inner_right = footer.x + footer.width - (step::GAP_M + COMPOSER_PADDING);
        assert!(
            (inner_right - laid.footer_drawn_right).abs() <= 1.0,
            "trailing group ends at the footer's edge at {width}: drawn to {} in {footer:?}",
            laid.footer_drawn_right
        );
        // What a narrow pane hides from sight stays in what a screen
        // reader is told.
        let names = laid.footer_names.join(" | ");
        for choice in [
            "Choose a model, now Claude Sonnet 4.5",
            "Choose permissions, now Auto-accept edits",
        ] {
            assert!(names.contains(choice), "{choice:?} at {width}: {names}");
        }
        assert!(
            names.contains("Account: Synthetic account with a long name"),
            "{names}"
        );
        let ring = laid
            .footer_names
            .iter()
            .find(|name| name.starts_with("42% of context used"))
            .unwrap_or_else(|| panic!("the ring is named at {width}: {names}"));
        assert!(!ring.contains("$1.23"), "{ring}");
        assert!(!names.contains("$1.23"), "{names}");
        // The conversation's state closes the transcript, never the footer.
        for status in ["Finished", "Ready", "Working", "Responding"] {
            assert!(
                !text.contains(status),
                "{status} in footer at {width}: {text}"
            );
        }
    }
}

/// A settled Codex conversation in `mode`, offering Codex's modes.
fn furnished_codex(mode: Option<&str>) -> (Runtime, Arc<ClientHandle>) {
    let (mut runtime, handle) = furnished_runtime();
    runtime.session.launch.provider = Provider::Codex;
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.capabilities.permission_modes = draft_permission_modes(Provider::Codex);
    snapshot.permission_mode = mode.map(str::to_owned);
    (runtime, handle)
}

/// A wide pane offers a read-only Codex chat its edits before the mode. Where
/// there is no room for that the menu alone does, and nothing is squeezed.
#[test]
fn a_read_only_codex_chat_offers_edits_where_the_footer_has_room() {
    let roles = [
        "chat-model-picker",
        "chat-permission-picker",
        ALLOW_EDITS_CONTROL,
    ];
    for width in [280.0_f32, 439.0, 470.0, 599.0, 600.0, 900.0] {
        let (runtime, _handle) = furnished_codex(Some("readOnly"));
        let laid = lay_out(&runtime, width, Some(fixture_accounts()), &roles);
        let footer = laid.footer;
        assert!(laid.controls.contains_key("chat-permission-picker"));
        let wide = FooterFit::for_width(width) == FooterFit::Wide;
        assert_eq!(laid.controls.contains_key(ALLOW_EDITS_CONTROL), wide);
        if !wide {
            continue;
        }
        let mode = laid.controls["chat-permission-picker"];
        let edits = laid.controls[ALLOW_EDITS_CONTROL];
        assert!(edits.x + edits.width <= mode.x, "{mode:?} {edits:?}");
        for role in roles {
            let control = laid.controls[role];
            assert!(
                control.x >= footer.x && control.x + control.width <= footer.x + footer.width,
                "{role} stays inside the footer at {width}: {control:?} in {footer:?}"
            );
        }
        assert!(
            laid.footer_names.iter().any(|name| name == "Allow edits"),
            "{:?}",
            laid.footer_names
        );
    }

    let offered = |runtime: &Runtime| {
        lay_out(runtime, 900.0, None, &roles)
            .controls
            .contains_key(ALLOW_EDITS_CONTROL)
    };
    assert!(offered(&furnished_codex(Some("on-request/read-only")).0));
    // The press would also change when Codex asks in the first three.
    for mode in [
        Some("untrusted/read-only"),
        Some("on-failure/read-only"),
        Some("never/read-only"),
        Some("workspaceWrite"),
        Some("yolo"),
        None,
    ] {
        assert!(!offered(&furnished_codex(mode).0), "{mode:?}");
    }
    let (mut runtime, _handle) = furnished_codex(Some("readOnly"));
    runtime.read_only_is_default.set(true);
    assert!(!offered(&runtime), "the person made this the default");
    runtime.read_only_is_default.set(false);
    runtime.draft_permission.pending = Some(1);
    assert!(!offered(&runtime), "what it starts in is still being read");
    runtime.draft_permission.pending = None;
    Arc::make_mut(&mut runtime.snapshot)
        .capabilities
        .permission_modes
        .retain(|mode| mode != EDITING_MODE);
    assert!(!offered(&runtime), "Codex doesn't offer it here");
}

/// It works during a turn as well, so nothing comes, goes or moves with one.
#[test]
fn a_turn_keeps_allow_edits_where_it_is() {
    let roles = [
        "chat-model-picker",
        "chat-permission-picker",
        ALLOW_EDITS_CONTROL,
    ];
    for width in [600.0_f32, 900.0] {
        let (mut runtime, _handle) = furnished_codex(Some("readOnly"));
        let mut laid = |busy| {
            Arc::make_mut(&mut runtime.snapshot).busy = busy;
            lay_out(&runtime, width, Some(fixture_accounts()), &roles)
        };
        let resting = laid(false);
        let turn = laid(true);
        assert!(turn.controls.contains_key(ALLOW_EDITS_CONTROL));
        assert_eq!(turn.controls, resting.controls, "at {width}");
        assert_eq!(turn.footer.height, resting.footer.height);
    }
}

/// Where the turn changes files already, the button would only take the mode
/// picked for the next one back.
#[test]
fn a_turn_that_edits_is_offered_no_edits() {
    let (mut runtime, _handle) = furnished_codex(Some("workspaceWrite"));
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.busy = true;
    snapshot.next_permission_mode = Some("readOnly".into());
    let offered = |runtime: &Runtime| {
        let laid = lay_out(
            runtime,
            900.0,
            Some(fixture_accounts()),
            &[ALLOW_EDITS_CONTROL],
        );
        laid.controls.contains_key(ALLOW_EDITS_CONTROL)
    };
    assert!(!offered(&runtime));
    Arc::make_mut(&mut runtime.snapshot).permission_mode = Some("untrusted/read-only".into());
    assert!(offered(&runtime));

    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.permission_mode = None;
    snapshot.granted_access = Some(chat::permission_mode::GrantedAccess {
        holder: chat::permission_mode::GrantHolder::Subagents,
        turn_mode: Some("workspaceWrite".into()),
        workspace_edits: false,
    });
    assert!(!offered(&runtime));
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.granted_access.as_mut().unwrap().turn_mode = Some("readOnly".into());
    assert!(offered(&runtime));
}

/// A mode that nobody can name is said to be Codex's own, and only once that
/// is known: until then the control names no permissions at all.
#[test]
fn permissions_codex_does_not_name_are_said_to_be_its_own() {
    let says = |runtime: &Runtime| {
        let laid = lay_out(runtime, 900.0, None, &[]);
        let shown = |label: &str| laid.footer_text.iter().any(|text| text == label);
        (shown("Codex’s own permissions"), shown("Permissions"))
    };
    let (mut runtime, _handle) = furnished_codex(None);
    Arc::make_mut(&mut runtime.snapshot).ready = true;
    assert_eq!(says(&runtime), (true, false));
    Arc::make_mut(&mut runtime.snapshot).ready = false;
    assert_eq!(says(&runtime), (false, true));

    runtime.connection = Connection::Draft;
    assert_eq!(says(&runtime), (false, true), "nothing was read yet");
    let recipe = runtime.session.launch.recipe.clone();
    runtime
        .draft_permission
        .select(Provider::Codex, &recipe, None);
    assert_eq!(says(&runtime), (true, false));
    runtime.draft_permission.pending = Some(1);
    assert_eq!(says(&runtime), (false, true));
    runtime.draft_permission.pending = None;

    // Codex's own don't stand in for a mode the person used last.
    let recipe = &mut runtime.session.launch.recipe;
    recipe
        .environment
        .insert(REMEMBERED_DRAFT_PERMISSION.into(), "readOnly".into());
    let recipe = recipe.clone();
    runtime
        .draft_permission
        .select(Provider::Codex, &recipe, None);
    assert_eq!(says(&runtime), (false, true));
}

/// One press asks for edits in this chat only, whether or not a turn runs.
#[test]
fn allow_edits_takes_one_press_at_any_time() {
    use iced::{advanced::Layout, mouse};
    for busy in [false, true] {
        let (mut runtime, _handle) = furnished_codex(Some("readOnly"));
        Arc::make_mut(&mut runtime.snapshot).busy = busy;
        let renderer = crate::app::tests::headless_renderer();
        let viewport = iced::Rectangle::with_size(iced::Size::new(360.0, 80.0));
        let mut element = runtime.allow_edits();
        let (mut tree, node) = laid_out(&mut element, &renderer, viewport.size());
        let accessible =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let button = button_bounds(&accessible, "Allow edits").expect("the button is mounted");
        let mut messages = vec![];
        click(
            &mut element,
            &mut tree,
            Layout::new(&node),
            &renderer,
            mouse::Cursor::Available(centre(button)),
            &viewport,
            &mut messages,
        );
        let asked = messages.iter().any(|message| {
            matches!(
                message,
                Message::ChatUi(Action::AllowEdits(target)) if *target == runtime.target
            )
        });
        assert!(asked, "busy {busy}");
    }
}

#[test]
fn composer_status_bar_hides_branch_cost_and_schedule_by_default_and_toggles_every_item() {
    use crate::settings::{ComposerStatusBar, ComposerStatusBarItem};

    let roles = [
        "chat-account-picker",
        "chat-model-picker",
        "chat-permission-picker",
    ];
    let place = Place {
        works_in: None,
        branch: Some("feat/status-bar".into()),
        scope: None,
        fitted: false,
    };
    let (mut runtime, _handle) = furnished_runtime();
    // A chat on a loop, every half hour.
    Arc::make_mut(&mut runtime.snapshot).schedule = chat::Schedule {
        jobs: vec![chat::ScheduledJob {
            id: "loop".into(),
            cron: "17,47 * * * *".into(),
            description: "17,47 * * * *".into(),
            prompt: "check CI".into(),
            recurring: true,
            next_at: Some(chat::now_ms().unwrap() + 20 * 60_000),
            ..Default::default()
        }],
        kept: true,
        ..Default::default()
    };

    // Defaults hide branch, cost and schedule even when present, while keeping
    // account, model, permissions, and context visible.
    let defaults = lay_out_with_status_bar(
        &runtime,
        900.0,
        place.clone(),
        ComposerStatusBar::default(),
        Some(fixture_accounts()),
        &roles,
    );
    let default_text = defaults.footer_text.join(" | ");
    assert!(!default_text.contains("feat/status-bar"), "{default_text}");
    assert!(!default_text.contains("$1.23"), "{default_text}");
    assert!(!default_text.contains("Every 30 min"), "{default_text}");
    assert!(
        !defaults
            .footer_names
            .iter()
            .any(|name| name.starts_with("Scheduled")),
        "{:?}",
        defaults.footer_names
    );
    assert!(default_text.contains("Synthetic account"), "{default_text}");
    assert!(default_text.contains("Claude Sonnet 4.5"), "{default_text}");
    assert!(default_text.contains("Auto-accept edits"), "{default_text}");
    assert!(default_text.contains("42% used"), "{default_text}");

    // Opting in shows branch and cost in wide and narrow panes, and includes
    // cost in the tight-mode ring label when the dollar text gives way.
    let all_shown = ComposerStatusBar {
        branch: true,
        account: true,
        model: true,
        permissions: true,
        context: true,
        cost: true,
        schedule: true,
    };
    for width in [900.0_f32, 520.0, 320.0] {
        let laid = lay_out_with_status_bar(
            &runtime,
            width,
            place.clone(),
            all_shown,
            Some(fixture_accounts()),
            &roles,
        );
        let text = laid.footer_text.join(" | ");
        let names = laid.footer_names.join(" | ");
        let roomy = FooterFit::for_width(width) != FooterFit::Tight;
        assert_eq!(text.contains("feat/status-bar"), roomy, "{width}: {text}");
        assert_eq!(text.contains("$1.23"), roomy, "{width}: {text}");
        // Shown, the schedule says how often in words, never its cron.
        assert_eq!(text.contains("Every 30 min"), roomy, "{width}: {text}");
        assert!(!text.contains("17,47"), "{width}: {text}");
        assert!(
            names.contains("Scheduled: Every 30 min · next"),
            "{width}: {names}"
        );
        let ring = laid
            .footer_names
            .iter()
            .find(|name| name.starts_with("42% of context used"))
            .unwrap_or_else(|| panic!("ring missing at {width}: {names}"));
        assert_eq!(ring.contains("$1.23"), !roomy, "{width}: {ring}");
        assert!(names.contains("$1.23"), "{width}: {names}");
    }

    // Hiding every item leaves none of the status controls or labels rendered.
    let all_hidden = ComposerStatusBar {
        branch: false,
        account: false,
        model: false,
        permissions: false,
        context: false,
        cost: false,
        schedule: false,
    };
    let hidden = lay_out_with_status_bar(
        &runtime,
        900.0,
        place.clone(),
        all_hidden,
        Some(fixture_accounts()),
        &roles,
    );
    assert!(hidden.controls.is_empty(), "{:?}", hidden.controls);
    assert!(hidden.footer_text.is_empty(), "{:?}", hidden.footer_text);
    assert!(hidden.footer_names.is_empty(), "{:?}", hidden.footer_names);

    // Keyboard shortcuts that open a hidden picker still mount that picker's
    // anchor while open so the user is never stranded without its popover.
    runtime.model_picker = Some(ModelPicker::default());
    runtime.permission_picker = true;
    let opened = lay_out_with_status_bar(
        &runtime,
        900.0,
        place.clone(),
        all_hidden,
        Some(fixture_accounts()),
        &roles,
    );
    for role in ["chat-model-picker", "chat-permission-picker"] {
        assert!(
            opened.controls.contains_key(role),
            "{role} should remain mounted while its picker is open"
        );
    }
    runtime.connection = Connection::Draft;
    runtime.account_picker = true;
    let opened_draft = lay_out_with_status_bar(
        &runtime,
        900.0,
        place,
        all_hidden,
        Some(fixture_accounts()),
        &roles,
    );
    assert!(
        opened_draft.controls.contains_key("chat-account-picker"),
        "chat-account-picker should remain mounted while its picker is open in a draft"
    );

    // Right-click menu exposes every status bar item and only adds Reset when
    // customized away from defaults.
    let default_menu = composer_status_bar_menu(ComposerStatusBar::default());
    assert_eq!(default_menu.len(), ComposerStatusBarItem::ALL.len());
    let custom_menu = composer_status_bar_menu(all_shown);
    assert_eq!(custom_menu.len(), ComposerStatusBarItem::ALL.len() + 2);
}

/// Every drawing asks for the branch, so it is looked up only for a bar that
/// shows it.
#[test]
fn a_chats_place_names_its_worktrees_branch_only_where_the_bar_shows_it() {
    use crate::model::{ProjectId, WorktreeId};
    use crate::repository::RepositoryId;
    use crate::sidebar::{SidebarProject, SidebarWorktree};

    let (mut runtime, _handle) = furnished_runtime();
    runtime.session.launch.recipe.working_directory = "/repo/.worktrees/fix/src".into();
    let target = runtime.target;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards.insert(
        target.card,
        crate::app::CardRuntime::Chat(Box::new(runtime)),
    );
    let row = |path: &str, branch: &str| {
        SidebarWorktree::from_durable(WorktreeId::new(), path.into(), Some(branch.into()))
    };
    *app.sidebar_model.projects = vec![SidebarProject::new(
        ProjectId::new(),
        RepositoryId::new(),
        "repo".into(),
        "/repo/.git".into(),
        vec![row("/repo", "main"), row("/repo/.worktrees/fix", "fix")],
        vec![],
    )];
    for (shown, branch) in [(false, None), (true, Some("fix"))] {
        app.settings.composer_status_bar.branch = shown;
        let place = app.chat_place(app.chat_runtime(target).unwrap());
        assert_eq!(place.branch.as_deref(), branch);
    }
}

/// Under a split pane's width the model is still named, in the room the
/// account's ring, the permission mode and the context ring leave it, and its
/// name is the first thing cut.
#[test]
fn the_tightest_footer_names_the_model_where_it_has_room() {
    let roles = [
        "chat-account-picker",
        "chat-model-picker",
        "chat-permission-picker",
    ];
    let lay = |width: f32| {
        let (mut runtime, _handle) = furnished_runtime();
        runtime.connection = Connection::Draft;
        let snapshot = Arc::make_mut(&mut runtime.snapshot);
        snapshot.models[0].id = "default".into();
        snapshot.models[0].label = "Default (Opus 5.5)".into();
        snapshot.selected_model = Some("default".into());
        snapshot.active_model = None;
        snapshot.reasoning = None;
        lay_out(&runtime, width, Some(fixture_accounts()), &roles)
    };
    // How much of the model's name is drawn. A default is named by what it
    // resolves to, which is what a cut would take.
    let named = |laid: &Laid| {
        laid.placed_text
            .iter()
            .find(|(bounds, text)| text == "Opus 5.5" && laid.footer.contains(bounds.center()))
            .map(|(bounds, _)| bounds.width)
            .expect("the footer names the model")
    };
    let whole = named(&lay(439.0));
    assert!(whole > FOOTER_NAME_LEAST, "{whole}");
    for width in [439.0_f32, 400.0, 380.0, 340.0, 320.0, 300.0, 280.0] {
        assert_eq!(FooterFit::for_width(width), FooterFit::Tight);
        let laid = lay(width);
        let name = named(&laid);
        if width >= 380.0 {
            assert!((name - whole).abs() <= 0.5, "{name} of {whole} at {width}");
        }
        assert!(
            name == 0.0 || name >= FOOTER_NAME_LEAST - 0.5,
            "a sliver of the name at {width}: {name}"
        );
        let [account, model, permissions] = roles.map(|role| laid.controls[role]);
        assert!(
            account.x + account.width <= model.x + 0.5
                && model.x + model.width <= permissions.x + 0.5,
            "nothing overlaps at {width}: {account:?} {model:?} {permissions:?}"
        );
        assert!(
            model.width >= TIGHT_MODEL_LEAST - 0.5 && permissions.width >= 64.0,
            "both stay in reach at {width}: {model:?} {permissions:?}"
        );
        // Said whole, however it is drawn.
        assert!(
            laid.footer_names
                .iter()
                .any(|name| name == "Choose a model, now Default (Opus 5.5)"),
            "{:?}",
            laid.footer_names
        );
    }
}

/// A pane that works in another project says so in the tightest footer too,
/// where that name gives way before the account's ring and chevron do.
#[test]
fn a_projects_name_never_takes_the_accounts_room() {
    let roles = [
        "chat-account-picker",
        "chat-model-picker",
        "chat-permission-picker",
    ];
    let lay = |width: f32, works_in: Option<&str>| {
        let (mut runtime, _handle) = furnished_runtime();
        runtime.connection = Connection::Draft;
        lay_out_with_status_bar(
            &runtime,
            width,
            Place {
                works_in: works_in.map(Into::into),
                ..Place::default()
            },
            crate::settings::ComposerStatusBar::default(),
            Some(fixture_accounts()),
            &roles,
        )
    };
    for width in [439.0_f32, 380.0, 320.0, 280.0] {
        let alone = lay(width, None).controls["chat-account-picker"];
        for project in ["api · main", "a-project-with-a-long-name · dev"] {
            let laid = lay(width, Some(&format!("Works in {project}")));
            let [account, model, permissions] = roles.map(|role| laid.controls[role]);
            assert!(
                (account.width - alone.width).abs() <= 0.5,
                "the account keeps its width beside {project} at {width}: {account:?}"
            );
            assert!(
                account.x + account.width <= model.x + 0.5
                    && model.x + model.width <= permissions.x + 0.5
                    && permissions.x + permissions.width <= laid.footer.x + laid.footer.width,
                "nothing overlaps at {width}: {account:?} {model:?} {permissions:?}"
            );
            let place = laid
                .placed_text
                .iter()
                .find(|(bounds, text)| text == project && laid.footer.contains(bounds.center()))
                .map(|(bounds, _)| *bounds)
                .expect("the footer names the project");
            // A short place can be read down to here.
            if project == "api · main" && width >= 380.0 {
                assert!(place.width >= 40.0, "{place:?} at {width}");
            }
            assert!(
                laid.footer_names.contains(&format!("Works in {project}")),
                "{:?}",
                laid.footer_names
            );
            assert!(place.x + place.width <= account.x + 0.5, "{place:?}");
        }
    }
}

/// While a session connects or changes account, the footer's names stay as
/// they were, on the one line they were on.
#[test]
fn a_transition_leaves_the_tightest_footer_as_it_was() {
    for width in [439.0_f32, 320.0, 280.0] {
        let lay = |transitioning: bool| {
            let (mut runtime, _handle) = furnished_runtime();
            let snapshot = Arc::make_mut(&mut runtime.snapshot);
            snapshot.models[0].id = "default".into();
            snapshot.models[0].label = "Default (Opus 5.5)".into();
            snapshot.selected_model = Some("default".into());
            snapshot.active_model = None;
            snapshot.reasoning = None;
            lay_out_in_transition(
                &runtime,
                transitioning,
                width,
                Place::default(),
                crate::settings::ComposerStatusBar::default(),
                Some(fixture_accounts()),
                &[],
            )
        };
        let (idle, moving) = (lay(false), lay(true));
        assert_eq!(
            moving.footer.height, idle.footer.height,
            "the footer keeps its height at {width}"
        );
        for name in ["Opus 5.5", "Auto-accept edits"] {
            assert!(
                moving.footer_text.iter().any(|text| text == name),
                "{name} at {width}: {:?}",
                moving.footer_text
            );
        }
    }
}

#[test]
fn a_default_is_named_by_its_model_where_room_is_short() {
    for (label, short) in [
        ("Default (Opus 5.5)", "Opus 5.5"),
        ("Default (Opus 5.5) · High", "Opus 5.5 · High"),
        (
            "Default (Opus (1M context)) · Fast",
            "Opus (1M context) · Fast",
        ),
        ("Default model", "Default model"),
        ("Opus 5.5 · High", "Opus 5.5 · High"),
    ] {
        assert_eq!(without_default(label.into()), short);
    }
}

/// In a split pane the account's name is what gives way as the pane
/// narrows: the model, the permission mode and a blocked permission's
/// control keep their width, and the name, cut short and then left out as
/// the room runs out, stays to the left of them.
#[test]
fn a_split_pane_cuts_the_account_name_before_the_controls_beside_it() {
    let roles = [
        "chat-account-picker",
        "chat-model-picker",
        "chat-permission-picker",
        "chat-permission-resolve",
    ];
    let lay = |width: f32, blocked: bool| {
        let (mut runtime, _handle) = furnished_runtime();
        runtime.connection = Connection::Draft;
        if blocked {
            Arc::make_mut(&mut runtime.snapshot)
                .permission_denials
                .push(chat::PermissionDenial {
                    tool_use_id: "toolu_1".into(),
                    tool_name: "Bash".into(),
                    tool_input: None,
                    reason: "Not allowed".into(),
                    reason_type: None,
                    agent_id: None,
                });
        }
        lay_out(&runtime, width, Some(fixture_accounts()), &roles)
    };
    for blocked in [false, true] {
        let roomy = lay(599.0, blocked);
        let mut drawn = f32::INFINITY;
        for width in [599.0_f32, 520.0, 470.0, 440.0] {
            assert_eq!(FooterFit::for_width(width), FooterFit::Narrow);
            let laid = lay(width, blocked);
            // At 440 the model, permission mode and spend leave the leading
            // group almost nothing, the name nothing at all.
            for role in ["chat-model-picker", "chat-permission-picker"]
                .into_iter()
                .chain((blocked && width > 440.0).then_some("chat-permission-resolve"))
            {
                assert!(
                    (laid.controls[role].width - roomy.controls[role].width).abs() <= 0.5,
                    "{role} keeps its width at {width} (blocked {blocked}): {:?} vs {:?}",
                    laid.controls[role],
                    roomy.controls[role]
                );
            }
            let account = laid.controls["chat-account-picker"];
            assert!(
                account.width <= roomy.controls["chat-account-picker"].width + 0.5,
                "the account gives way at {width}: {account:?}"
            );
            let name = laid
                .placed_text
                .iter()
                .find(|(bounds, text)| {
                    text.starts_with("Synthetic account") && laid.footer.contains(bounds.center())
                })
                .map_or(0.0, |(bounds, _)| bounds.width);
            // It narrows with the pane, and is drawn while there is room.
            assert!(
                name <= drawn + 0.5,
                "the name narrows with the pane at {width} (blocked {blocked}): {name} after {drawn}"
            );
            // Never a sliver: drawn in its least room, or left out.
            assert!(
                name == 0.0 || name >= FOOTER_NAME_LEAST - 0.5,
                "a sliver of the name at {width} (blocked {blocked}): {name}"
            );
            // A blocked-permission action takes room of its own, so the
            // account name drops out earlier when one is shown.
            if width >= if blocked { 599.0 } else { 520.0 } {
                assert!(
                    name > 0.0,
                    "the name is drawn at {width} (blocked {blocked})"
                );
            }
            drawn = name;
            let next = if blocked {
                laid.controls["chat-permission-resolve"].x
            } else {
                laid.controls["chat-model-picker"].x
            };
            assert!(
                account.x + account.width <= next + 0.5,
                "the account stays left of what follows at {width} (blocked {blocked}): \
                 {account:?} before {next}"
            );
        }
    }
}

/// The account's usage ring stands where its avatar would, inside the
/// footer at every width, and says its window and figure to a screen
/// reader. A sole account shows the ring alone: there is no picker to open,
/// so no control to focus.
#[test]
fn the_account_ring_fits_the_footer_and_a_sole_account_offers_no_picker() {
    let gauge = crate::app::account_ui::AccountGauge {
        fraction: 0.05,
        tone: crate::app::account_ui::ChipTone::Exhausted,
        out: false,
        label: "Session usage: 5% left".into(),
        shorter_warning: None,
        rows: Vec::new(),
        notes: Vec::new(),
    };
    let name = "Synthetic account with a long name";
    for width in [280.0_f32, 440.0, 560.0, 600.0, 900.0] {
        let fit = FooterFit::for_width(width);
        for choosable in [true, false] {
            // A draft, whose account can still be chosen.
            let (mut runtime, _handle) = furnished_runtime();
            runtime.connection = Connection::Draft;
            let accounts = ChatAccounts {
                current: name,
                gauge: Some(&gauge),
                choosable,
                choices: Default::default(),
                held: None,
                rerouted: None,
                movable: false,
                leaves: None,
            };
            let laid = lay_out(&runtime, width, Some(accounts), &["chat-account-picker"]);
            let names = laid.footer_names.join(" | ");
            let expected = if choosable {
                format!("Choose an account, now {name}, {}", gauge.label)
            } else {
                format!("Account: {name}, {}", gauge.label)
            };
            let (bounds, _) = laid
                .footer_name_bounds
                .iter()
                .zip(&laid.footer_names)
                .find(|(_, said)| **said == expected)
                .unwrap_or_else(|| {
                    panic!("{expected:?} is said at {width}, choosable {choosable}: {names}")
                });
            if !choosable {
                // The fixed account is one node, which its tooltip describes.
                let described = laid.footer_descriptions.get(&expected);
                assert!(
                    described.is_some_and(|said| said.contains("The only account signed in")),
                    "why it is fixed is said at {width}: {described:?}"
                );
            }
            let footer = laid.footer;
            assert!(
                bounds.x >= footer.x && bounds.x + bounds.width <= footer.x + footer.width,
                "the ring stays in the footer at {width}: {bounds:?} in {footer:?}"
            );
            assert_eq!(
                laid.controls.contains_key("chat-account-picker"),
                choosable,
                "a picker only where there is a choice, at {width}"
            );
            assert_eq!(
                // A split pane holds the name to its first characters.
                laid.footer_text.join(" | ").contains("Synthetic account"),
                fit != FooterFit::Tight,
                "the name is given beside the ring unless the footer is tight, at {width}"
            );
        }
    }
}

#[test]
fn the_footer_shows_a_critical_shorter_limit_beside_the_weekly_ring() {
    let gauge = crate::app::account_ui::AccountGauge {
        fraction: 0.48,
        tone: crate::app::account_ui::ChipTone::Current,
        out: false,
        label: "Weekly usage: 48% left, 5-hour: 6% left · 55m".into(),
        shorter_warning: Some((
            "5-hour: 6% left · 55m".into(),
            crate::app::account_ui::ChipTone::Low,
        )),
        rows: Vec::new(),
        notes: Vec::new(),
    };
    let name = "Account 2";
    for width in [280.0_f32, 440.0, 600.0, 900.0] {
        let fit = FooterFit::for_width(width);
        let (mut runtime, _handle) = furnished_runtime();
        runtime.connection = Connection::Draft;
        let accounts = ChatAccounts {
            current: name,
            gauge: Some(&gauge),
            choosable: true,
            choices: Default::default(),
            held: None,
            rerouted: None,
            movable: false,
            leaves: None,
        };
        let laid = lay_out(&runtime, width, Some(accounts), &["chat-account-picker"]);
        let expected_name =
            format!("Choose an account, now {name}, Weekly usage: 48% left, 5-hour: 6% left · 55m");
        let (bounds, _) = laid
            .footer_name_bounds
            .iter()
            .zip(&laid.footer_names)
            .find(|(_, said)| **said == expected_name)
            .unwrap_or_else(|| {
                panic!(
                    "shorter warning is spoken at {width}: {:?}",
                    laid.footer_names
                )
            });
        assert!(
            bounds.x >= laid.footer.x
                && bounds.x + bounds.width <= laid.footer.x + laid.footer.width,
            "the ring and shorter warning stay in the footer at {width}: {bounds:?} in {:?}",
            laid.footer
        );
        assert_eq!(
            laid.footer_text
                .iter()
                .any(|text| text.contains("5-hour: 6%")),
            fit != FooterFit::Tight,
            "shorter warning shows beside the ring unless the footer is tight, at {width}: {:?}",
            laid.footer_text
        );
    }
}

#[test]
fn footer_starts_and_ends_beneath_the_composer_glyphs() {
    let roles = [
        "chat-actions",
        "chat-account-picker",
        "chat-permission-picker",
        "chat-submit-0",
        "chat-dictate",
    ];
    let glyph = f32::from(design::ROW_ICON_SIZE);
    // Where the composer's `+` glyph starts, and where its last control's
    // glyph ends: the insets the footer's outer glyphs share.
    let glyph_left = |laid: &Laid| {
        let plus = laid.controls["chat-actions"];
        plus.x + (plus.width - glyph) / 2.0
    };
    let glyph_right = |laid: &Laid| {
        let last = ["chat-submit-0", "chat-dictate"]
            .iter()
            .filter_map(|role| laid.controls.get(*role))
            .max_by(|a, b| a.x.total_cmp(&b.x))
            .expect("the composer has a trailing control");
        last.x + (last.width + glyph) / 2.0
    };
    // A draft with something to send, so the composer ends on a control,
    // and nothing spent yet.
    let draft = || {
        let (mut runtime, handle) = furnished_runtime();
        runtime.connection = Connection::Draft;
        Arc::make_mut(&mut runtime.snapshot).usage = Default::default();
        runtime
            .attachments
            .push(chat::Attachment::file("/project/screenshot.png"));
        (runtime, handle)
    };
    for width in [320.0_f32, 470.0, 900.0] {
        // A draft's account is a picker. Leading the row, its glyph starts
        // beneath the `+`, inside its own padding, and its hover background
        // stays inside the composer's edge.
        let (runtime, _handle) = draft();
        let laid = lay_out(&runtime, width, Some(fixture_accounts()), &roles);
        let picker = laid.controls["chat-account-picker"];
        assert!(
            (picker.x + CONTROL_PADDING[1] - glyph_left(&laid)).abs() <= 1.0,
            "account glyph starts beneath `+` at {width}: {picker:?} vs {}",
            glyph_left(&laid)
        );
        assert!(
            picker.x >= laid.footer.x + step::GAP_M,
            "hover background stays in the column at {width}: {picker:?}"
        );
        // Nothing spent yet: the footer ends on the permission picker,
        // whose chevron ends beneath the composer's last glyph and whose
        // hover background stays inside the composer.
        let permissions = laid.controls["chat-permission-picker"];
        assert!(
            (permissions.x + permissions.width - CONTROL_PADDING[1] - glyph_right(&laid)).abs()
                <= 1.0,
            "permission chevron ends beneath the composer's last glyph at {width}: \
             {permissions:?} vs {}",
            glyph_right(&laid)
        );
        assert!(
            permissions.x + permissions.width <= laid.footer.x + laid.footer.width - step::GAP_M,
            "hover background stays in the column at {width}: {permissions:?}"
        );
        // Once the conversation starts the account is a label, its glyph
        // where the picker's was.
        let (runtime, _handle) = furnished_runtime();
        let laid = lay_out(&runtime, width, Some(fixture_accounts()), &roles);
        if FooterFit::for_width(width) != FooterFit::Tight {
            // The footer names the account beside its glyph, which leads the
            // row beneath `+`.
            let name = laid
                .placed_text
                .iter()
                .find(|(bounds, text)| {
                    text.starts_with("Synthetic account") && laid.footer.contains(bounds.center())
                })
                .unwrap_or_else(|| panic!("account named at {width}"))
                .0;
            let icon_left = name.x - f32::from(design::COMPACT_ICON_SIZE) - step::GAP_XS;
            assert!(
                (icon_left - glyph_left(&laid)).abs() <= 1.0,
                "account glyph starts beneath `+` at {width}: {icon_left} vs {}",
                glyph_left(&laid)
            );
        } else {
            let account = laid
                .footer_names
                .iter()
                .zip(&laid.footer_name_bounds)
                .find(|(name, _)| name.starts_with("Account: "))
                .unwrap_or_else(|| panic!("account glyph named at {width}"))
                .1;
            assert!(
                (account.x - (picker.x + CONTROL_PADDING[1])).abs() <= 1.0,
                "account label keeps the picker's place at {width}: {account:?} vs {picker:?}"
            );
        }
    }
}

#[test]
fn composer_stays_inset_with_and_without_a_conversation_title() {
    use iced::advanced::widget::Operation;
    struct Probe {
        id: widget::Id,
        bounds: Option<iced::Rectangle>,
    }
    impl Operation for Probe {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn container(&mut self, id: Option<&widget::Id>, bounds: iced::Rectangle) {
            if id == Some(&self.id) {
                self.bounds = Some(bounds);
            }
        }
    }
    let items = frame_cost::transcript(1);
    let renderer = crate::app::tests::headless_renderer();
    for title in [None, Some("Conversation".to_owned())] {
        for width in [280.0, 600.0] {
            let (mut runtime, _handle) = frame_cost::live_runtime(&items);
            Arc::make_mut(&mut runtime.snapshot).title = title.clone();
            let mut element = view_at(&runtime, width);
            let (mut tree, node) = laid_out(&mut element, &renderer, iced::Size::new(width, 700.0));
            let probe = operated(
                &mut element,
                &mut tree,
                &node,
                &renderer,
                Probe {
                    id: card_control_id(runtime.target.card, "chat-composer-surface"),
                    bounds: None,
                },
            );
            let bounds = probe.bounds.expect("composer surface");
            assert_eq!(bounds.x, step::GAP_M);
            assert_eq!(bounds.width, width - 2.0 * step::GAP_M);
        }
    }
}

fn inspector_chat_fixture(width: f32) -> (Cagents, CardId) {
    let mut items = frame_cost::transcript(1);
    items.truncate(1);
    if let ItemContent::Text { text, .. } = &mut items[0].content {
        *text = format!("{}restart safety.", "Review the retry change. ".repeat(12));
    }
    let (mut runtime, _handle) = frame_cost::live_runtime(&items);
    let mut app = crate::app::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    runtime.target.card = card;
    runtime.composer = text_editor::Content::with_text("retained draft").into();
    app.card_state_mut(card).unwrap().kind = CardKind::Chat(runtime.session.clone());
    app.cards.insert(card, CardRuntime::Chat(Box::new(runtime)));
    drop(app.workspace.resize_viewport(width));
    app.sync_pane_inspectors();
    (app, card)
}

/// A chat whose open inspector has something in every section: pull requests
/// with long titles and checks, running and finished subagents, and a
/// worktree with staged, unstaged, new and conflicted files, beside a plan,
/// commands left running, a wakeup and a mentioned pull request.
pub(in crate::app) fn busy_inspector() -> (Cagents, CardId) {
    use crate::work::{
        Checks, ConversationPullRequest, DiffStat, PullRequest, PullRequestState, Relation,
    };

    let (mut app, card) = inspector_chat_fixture(1600.0);
    app.sidebar_model = crate::sidebar::test_support::panel_model();
    app.sidebar_state = crate::sidebar::test_support::panel_state(&app.sidebar_model);
    let CardKind::Chat(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!("the fixture's pane is a chat")
    };
    session.launch.recipe.working_directory = "/repo/main".into();
    let conversation = session.id;
    let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) else {
        unreachable!("the fixture's chat is mounted")
    };
    runtime.session.launch.recipe.working_directory = "/repo/main".into();
    let subagent = |id: &str, kind: &str, status, waiting| chat::Subagent {
        id: id.into(),
        kind: kind.into(),
        description: "A long task description told apart from its name".into(),
        status,
        waiting,
        model: None,
        detail: String::new(),
        background: true,
        items: Vec::new(),
    };
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.plan = vec![
        plan_step("Reproduce the lost retry", chat::PlanState::Done),
        plan_step(
            "Hold the queue's order across a restart, in the daemon and the window alike",
            chat::PlanState::Active,
        ),
        plan_step("Run the focused tests", chat::PlanState::Pending),
    ];
    snapshot.plan_turn = Some(snapshot.turn_generation);
    snapshot.left_running =
        crate::agent::background::Tasks::new([crate::agent::background::Task::new(
            None,
            "npm run dev -- --host --port 4000",
            true,
        )]);
    snapshot.schedule.wakeup = Some(chat::Wakeup {
        at: chat::now_ms().unwrap() + 10 * 60_000,
        reason: "watching the checks".into(),
        prompt: String::new(),
        missed: false,
    });
    snapshot.subagents = vec![
        subagent(
            "scout",
            "Check the retry change against main",
            chat::ToolStatus::Running,
            false,
        ),
        subagent(
            "tests",
            "Run the interface tests",
            chat::ToolStatus::Running,
            true,
        ),
        subagent(
            "reader",
            "Read the earlier decisions",
            chat::ToolStatus::Succeeded,
            false,
        ),
    ];
    runtime.child_ordinals.observe(&runtime.snapshot.subagents);

    app.settings.show_mentioned_pull_requests = true;
    app.open_pane_inspector_now(card);
    drop(app.rebind_source_control());
    app.sync_pull_request_inspector();
    let repository = crate::github::GitHubRepoKey::new("example.invalid", None, "o", "r").unwrap();
    let row = |number: u64, title: &str, state, relation| ConversationPullRequest {
        repository: repository.clone(),
        number,
        relation,
        by_subagent: false,
        current_branch: number == 4021,
        pull_request: Some(PullRequest {
            number,
            title: title.into(),
            url: format!("https://example.invalid/o/r/pull/{number}"),
            state,
            draft: false,
            head_oid: String::new(),
            contains_local_head: true,
            checks: Some(Checks {
                passed: 11,
                failed: 1,
                pending: 2,
                cancelled: 0,
                skipped: 0,
            }),
            review: None,
            updated_at: String::new(),
            read: Some(crate::work::Read::new("reader", 0)),
            size: None,
            created_at: None,
            mergeable: None,
        }),
        observed_at_unix_ms: Some(1),
        diff: Some(DiffStat {
            additions: 1204,
            deletions: 318,
        }),
        checks: Vec::new(),
        changed_files: Some(14),
    };
    drop(
        app.handle_pull_request_ui(crate::app::pull_request_ui::tests::listed_rows(
            conversation,
            vec![
                row(
                    4021,
                    "Keep retries in order across a restart",
                    PullRequestState::Open,
                    Relation::Created,
                ),
                row(
                    4007,
                    "Cancel a stopped job's retry",
                    PullRequestState::Open,
                    Relation::Pushed,
                ),
                row(
                    3990,
                    "Say why a job was dropped",
                    PullRequestState::Merged,
                    Relation::Created,
                ),
                row(
                    3871,
                    "Count a retry once",
                    PullRequestState::Closed,
                    Relation::Mentioned,
                ),
            ],
        )),
    );
    (app, card)
}

/// At the narrowest inspector, as at its default width, every control of its
/// sections lies inside it and none lies over another.
#[test]
fn a_narrow_inspector_keeps_its_controls_apart_and_inside_it() {
    use iced::advanced::widget::{Operation, Tree, operation::Focusable};
    use iced::advanced::{Layout, layout};

    struct Controls(Vec<(Option<widget::Id>, iced::Rectangle)>);
    impl Operation for Controls {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: iced::Rectangle,
            _: &mut dyn Focusable,
        ) {
            self.0.push((id.cloned(), bounds));
        }
    }

    let (mut app, card) = busy_inspector();
    let renderer = crate::app::tests::headless_renderer();
    let size = iced::Size::new(1600.0, 1100.0);
    // A chat's inspector shows its folder's files only to search them.
    for files in [false, true] {
        if files {
            app.pane_inspectors
                .set_workspace_view(card, crate::app::context_sections::WorkspaceView::Search);
            app.pane_inspectors.set_workspace_folded(card, false);
        } else {
            app.pane_inspectors.clear_workspace_view(card);
        }
        for width in [200.0, 240.0, 300.0, 380.0] {
            app.settings.inspector_width = width;
            app.settings.inspector_fit = crate::settings::InspectorFit {
                narrow_width: Some(width),
                medium_width: Some(width),
                wide_width: Some(width),
                wider_width: Some(width),
                floating_width: None,
            };
            assert_eq!(app.pane_inspector_width(card), width);
            let mut element = app.card_view(card, true, false);
            let mut tree = Tree::new(&element);
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, size),
            );
            let mut controls = Controls(Vec::new());
            element.as_widget_mut().operate(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &mut controls,
            );
            let left = size.width - width;
            let inside: Vec<_> = controls
                .0
                .into_iter()
                .filter(|(_, bounds)| bounds.center_x() > left && bounds.width > 0.0)
                .collect();
            assert!(inside.len() > 12, "{width}: {} controls", inside.len());
            for (index, (id, bounds)) in inside.iter().enumerate() {
                assert!(
                    bounds.x >= left - 0.5 && bounds.x + bounds.width <= size.width + 0.5,
                    "{width}, files {files}: {id:?} at {bounds:?} leaves the inspector"
                );
                for (other, over) in &inside[index + 1..] {
                    let shared = bounds.intersection(over);
                    let nested =
                        |inner: &iced::Rectangle, outer: &iced::Rectangle| inner.is_within(outer);
                    assert!(
                        shared.is_none_or(|shared| shared.width <= 0.5 || shared.height <= 0.5)
                            || nested(bounds, over)
                            || nested(over, bounds),
                        "{width}, files {files}: {id:?} at {bounds:?} lies over {other:?} at {over:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn the_first_message_rests_clear_of_the_inspector_toggle_and_ends_with_the_composer() {
    use iced::advanced::widget::{Operation, operation::Focusable};
    struct Bounds {
        toggle: widget::Id,
        row: Option<iced::Rectangle>,
        composer_id: widget::Id,
        composer: Option<iced::Rectangle>,
        button: Option<iced::Rectangle>,
    }
    impl Operation for Bounds {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn custom(
            &mut self,
            _: Option<&widget::Id>,
            _: iced::Rectangle,
            state: &mut dyn std::any::Any,
        ) {
            if let Some(policy) = state.downcast_mut::<virtualized::PlaceholderPolicy>() {
                policy.wanted = Some(scroll::item_id("0-prompt"));
            }
        }
        fn container(&mut self, id: Option<&widget::Id>, bounds: iced::Rectangle) {
            if id == Some(&scroll::item_id("0-prompt")) {
                self.row = Some(bounds);
            }
            if id == Some(&self.composer_id) {
                self.composer = Some(bounds);
            }
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: iced::Rectangle,
            _: &mut dyn Focusable,
        ) {
            if id == Some(&self.toggle) {
                self.button = Some(bounds);
            }
        }
    }
    let renderer = crate::app::tests::headless_renderer();
    // Closed, and open but deferred in a pane too narrow to dock it, which
    // floats the same toggle.
    for (width, deferred) in [
        (420.0, false),
        (720.0, false),
        (1440.0, false),
        (600.0, true),
    ] {
        let (mut app, card) = inspector_chat_fixture(if deferred { 1600.0 } else { width });
        if deferred {
            app.open_pane_inspector_now(card);
            drop(app.workspace.resize_viewport(width));
            app.sync_pane_inspectors();
            assert!(app.pane_inspectors.is_deferred(card));
        }
        assert!(app.pane_shows_inspector_toggle(card));
        let mut element = app.card_view(card, true, false);
        let (mut tree, node) = laid_out(&mut element, &renderer, iced::Size::new(width, 800.0));
        let bounds = operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            Bounds {
                toggle: card_control_id(card, "inspector.toggle"),
                composer_id: card_control_id(card, "chat-composer-surface"),
                row: None,
                composer: None,
                button: None,
            },
        );
        let row = bounds.row.expect("rendered first user row");
        let button = bounds
            .button
            .expect("floating toggle remains in focus tree");
        let composer = bounds.composer.expect("composer remains mounted");
        let reading = width.min(super::super::layout::READING_COLUMN);
        assert_eq!(composer.x, (width - reading) / 2.0 + step::GAP_M);
        assert_eq!(composer.width, reading - 2.0 * step::GAP_M);
        assert!(
            row.x + row.width <= button.x || row.y >= button.y + button.height,
            "{width}: the toggle {button:?} covers the first message {row:?}"
        );
        assert!(
            (row.x + row.width - (composer.x + composer.width)).abs() <= 1.0,
            "{width}: row {row:?} should match composer right edge {composer:?}"
        );
        assert!(
            (button.y - crate::app::pane_inspector::TOGGLE_INSET).abs() <= 0.5,
            "{width}: {button:?}"
        );
    }
}

/// The open inspector's toggle ends the title's line, over the line of
/// actions on the chat's folder.
#[test]
fn inspector_open_header_keeps_its_toggle_over_the_folders_actions() {
    use iced::advanced::widget::{Operation, operation::Focusable};
    #[derive(Default)]
    struct HeaderBounds {
        panel: Option<iced::Rectangle>,
        toggle: Option<iced::Rectangle>,
        controls: Vec<iced::Rectangle>,
        panel_id: Option<widget::Id>,
        toggle_id: Option<widget::Id>,
    }
    impl Operation for HeaderBounds {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn container(&mut self, id: Option<&widget::Id>, bounds: iced::Rectangle) {
            if id == self.panel_id.as_ref() {
                self.panel = Some(bounds);
            }
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: iced::Rectangle,
            _: &mut dyn Focusable,
        ) {
            if id == self.toggle_id.as_ref() {
                self.toggle = Some(bounds);
            } else {
                self.controls.push(bounds);
            }
        }
    }
    let (mut app, card) = inspector_chat_fixture(1440.0);
    app.sidebar_model = sidebar::test_support::panel_model();
    app.sidebar_state = sidebar::test_support::panel_state(&app.sidebar_model);
    app.open_pane_inspector_now(card);
    let renderer = crate::app::tests::headless_renderer();
    let mut element = app.card_view(card, true, false);
    let (mut tree, node) = laid_out(&mut element, &renderer, iced::Size::new(1440.0, 800.0));
    let bounds = operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        HeaderBounds {
            panel_id: Some(card_control_id(card, "inspector.panel")),
            toggle_id: Some(card_control_id(card, "inspector.toggle")),
            ..Default::default()
        },
    );
    let panel = bounds.panel.expect("mounted inspector");
    let toggle = bounds.toggle.expect("header toggle");
    let (beside, beneath): (Vec<&iced::Rectangle>, Vec<&iced::Rectangle>) = bounds
        .controls
        .iter()
        .filter(|control| control.x >= panel.x && control.y + control.height > toggle.y)
        .partition(|control| control.y < toggle.y + toggle.height);
    assert!(!beside.is_empty(), "the title is a control of its own");
    for control in beside {
        assert!(
            control.x + control.width <= toggle.x,
            "{control:?} comes before the toggle {toggle:?}"
        );
    }
    let next = beneath
        .iter()
        .map(|control| control.y - toggle.y - toggle.height)
        .min_by(f32::total_cmp)
        .expect("the folder's actions");
    assert!(
        next < step::GAP_S,
        "the actions follow right under the toggle {toggle:?}, not {next} on"
    );
}

#[test]
fn inspector_saved_admission_actions_clear_the_floating_toggle() {
    use iced::runtime::user_interface::{Cache, UserInterface};
    for width in [300.0, 420.0, 720.0] {
        let (mut app, card) = inspector_chat_fixture(width);
        let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) else {
            panic!("fixture chat")
        };
        runtime.connection = Connection::AwaitingAdmission;
        let mut renderer = crate::app::tests::headless_renderer();
        let ui = UserInterface::build(
            app.card_view(card, true, false),
            iced::Size::new(width, 800.0),
            Cache::new(),
            &mut renderer,
        );
        let nodes = ui.a11y_nodes(iced::mouse::Cursor::Unavailable);
        let all = a11y_nodes(&nodes).collect::<Vec<_>>();
        let copy = all
            .iter()
            .find(|node| node.node().label() == Some("Copy saved draft"))
            .and_then(|node| node.node().bounds())
            .expect("copy saved draft control");
        let toggle = all
            .iter()
            .find(|node| node.node().label() == Some("Toggle inspector"))
            .and_then(|node| node.node().bounds())
            .expect("floating toggle remains accessible");
        assert!(copy.width() > 0.0 && toggle.width() > 0.0);
    }
}

#[test]
fn an_inspector_floats_over_a_side_of_its_pane_and_escape_restores_the_retained_toggle_focus() {
    use iced::advanced::widget::{Operation, operation};
    use iced::futures::StreamExt;
    use iced::runtime::user_interface::{Cache, UserInterface};
    struct Panel {
        id: widget::Id,
        bounds: Option<iced::Rectangle>,
    }
    impl Operation for Panel {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn container(&mut self, id: Option<&widget::Id>, bounds: iced::Rectangle) {
            if id == Some(&self.id) {
                self.bounds = Some(bounds);
            }
        }
    }
    fn frame(
        app: &Cagents,
        card: CardId,
        width: f32,
        cache: Cache,
        task: Task<Message>,
        renderer: &mut cosmic::Renderer,
        event: Option<keyboard::Event>,
    ) -> (
        Cache,
        Option<widget::Id>,
        Option<iced::Rectangle>,
        Vec<Message>,
    ) {
        let mut ui = UserInterface::build(
            widget::row::with_children(
                app.workspace
                    .order()
                    .map(|id| app.card_view(id, true, false)),
            )
            .width(Length::Fill)
            .height(Length::Fill),
            iced::Size::new(width, 800.0),
            cache,
            renderer,
        );
        if let Some(mut stream) = iced::runtime::task::into_stream(task) {
            let executor = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap();
            while let Some(action) = executor.block_on(stream.next()) {
                if let iced::runtime::Action::Widget(mut op) = action {
                    loop {
                        ui.operate(renderer, &mut op);
                        match op.finish() {
                            operation::Outcome::Chain(next) => op = next,
                            _ => break,
                        }
                    }
                }
            }
        }
        let mut messages = Vec::new();
        if let Some(event) = event {
            let _ = ui.update(
                &[iced::Event::Keyboard(event)],
                iced::mouse::Cursor::Unavailable,
                renderer,
                &mut iced::advanced::clipboard::Null,
                &mut messages,
            );
        }
        let focused = std::sync::Arc::new(std::sync::Mutex::new(None));
        let sink = focused.clone();
        let mut find = operation::map(operation::focusable::find_focused(), move |id| {
            *sink.lock().unwrap() = Some(id)
        });
        ui.operate(renderer, &mut find);
        let _ = find.finish();
        let mut panel = Panel {
            id: card_control_id(card, "inspector.panel"),
            bounds: None,
        };
        ui.operate(renderer, &mut panel);
        let id = focused.lock().unwrap().clone();
        (ui.into_cache(), id, panel.bounds, messages)
    }
    let mut renderer = crate::app::tests::headless_renderer();
    for width in [420.0, 600.0] {
        let (mut app, card) = inspector_chat_fixture(width);
        let (cache, _, _, _) = frame(
            &app,
            card,
            width,
            Cache::new(),
            Task::none(),
            &mut renderer,
            None,
        );
        let opened = app.set_pane_inspector_open(card, true);
        let finished =
            app.advance_pane_inspector_transitions(Instant::now() + DIALOG_TRANSITION_DURATION);
        let (cache, focused, bounds, _) = frame(
            &app,
            card,
            width,
            cache,
            Task::batch([opened, finished]),
            &mut renderer,
            None,
        );
        assert_eq!(focused, Some(card_control_id(card, "inspector.toggle")));
        let bounds = bounds.expect("actual overlay panel");
        let floating = crate::layout_metrics::INSPECTOR_FLOATING_WIDTH;
        assert_eq!(
            (bounds.x, bounds.width),
            (width - floating, floating),
            "the inspector leaves the rest of the pane in view"
        );
        let closed = app.update(Message::KeyEvent {
            event: coded_key(keyboard::key::Named::Escape, keyboard::key::Code::Escape),
            captured: false,
        });
        assert!(!app.pane_inspectors.is_open(card));
        assert!(
            app.pane_content_inputs_blocked(card),
            "closing slide still covers content"
        );
        let (cache, _, _, _) = frame(&app, card, width, cache, closed, &mut renderer, None);
        let finished =
            app.advance_pane_inspector_transitions(Instant::now() + DIALOG_TRANSITION_DURATION);
        let (cache, focused, panel, _) =
            frame(&app, card, width, cache, finished, &mut renderer, None);
        assert!(panel.is_none());
        assert_eq!(
            focused,
            Some(card_control_id(card, "inspector.toggle")),
            "Escape returns focus after the slide"
        );
        let (_, focused, _, _) = frame(&app, card, width, cache, Task::none(), &mut renderer, None);
        assert_eq!(
            focused,
            Some(card_control_id(card, "inspector.toggle")),
            "focus survives the next retained frame"
        );
        let Some(CardRuntime::Chat(runtime)) = app.cards.get(&card) else {
            panic!("retained chat")
        };
        assert_eq!(runtime.composer.text(), "retained draft");
    }
    // Native focus can enter the left inspector by Tab while workspace
    // focus still names the right pane. Escape must follow native focus.
    for move_focus_during_close in [false, true] {
        let (mut app, left) = inspector_chat_fixture(840.0);
        let right = super::super::tests::draft_chat_for_provider(&mut app, Provider::Claude);
        for card in Arc::make_mut(&mut app.durable).cards.iter_mut() {
            card.width_fraction = 0.5;
        }
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        drop(app.workspace.resize_viewport(840.0));
        assert_eq!(app.workspace.focused(), Some(right));
        let opened = app.set_pane_inspector_open(left, true);
        let completed =
            app.advance_pane_inspector_transitions(Instant::now() + DIALOG_TRANSITION_DURATION);
        let (cache, focused, _, _) = frame(
            &app,
            left,
            840.0,
            Cache::new(),
            Task::batch([opened, completed]),
            &mut renderer,
            None,
        );
        assert_eq!(focused, Some(card_control_id(left, "inspector.toggle")));
        let escape = coded_key(keyboard::key::Named::Escape, keyboard::key::Code::Escape);
        let (cache, _, _, messages) = frame(
            &app,
            left,
            840.0,
            cache,
            Task::none(),
            &mut renderer,
            Some(escape),
        );
        let close = messages
            .into_iter()
            .find(|message| matches!(message, Message::ClosePaneInspector(card) if *card == left))
            .expect("actual focused inspector consumes Escape and names its own pane");
        let closed = app.update(close);
        assert!(!app.pane_inspectors.is_open(left));
        assert_eq!(app.workspace.focused(), Some(left));
        let (cache, _, _, _) = frame(&app, left, 840.0, cache, closed, &mut renderer, None);
        let expected = if move_focus_during_close {
            card_control_id(right, "chat-composer")
        } else {
            card_control_id(left, "inspector.toggle")
        };
        let newer_focus = if move_focus_during_close {
            iced::widget::operation::focus(expected.clone()).map(cosmic::Action::App)
        } else {
            Task::none()
        };
        let (cache, _, _, _) = frame(&app, left, 840.0, cache, newer_focus, &mut renderer, None);
        let finished =
            app.advance_pane_inspector_transitions(Instant::now() + DIALOG_TRANSITION_DURATION);
        let (_, focused, _, _) = frame(&app, left, 840.0, cache, finished, &mut renderer, None);
        assert_eq!(
            focused,
            Some(expected),
            "completion preserves a newer native focus choice"
        );
        drop(app.update(Message::ClosePaneInspector(left)));
        assert!(
            !app.pane_inspectors.is_open(left),
            "repeated Escape cannot reopen it"
        );
    }
}

#[test]
fn reading_column_is_stable_across_transcript_states() {
    use iced::advanced::widget::{Operation, operation};
    struct Probe {
        composer: widget::Id,
        transcript: widget::Id,
        editor: Option<iced::Rectangle>,
        viewport: Option<iced::Rectangle>,
        answer: Option<iced::Rectangle>,
    }
    impl Operation for Probe {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn custom(
            &mut self,
            _: Option<&widget::Id>,
            _: iced::Rectangle,
            state: &mut dyn std::any::Any,
        ) {
            if let Some(policy) = state.downcast_mut::<virtualized::PlaceholderPolicy>() {
                policy.wanted = Some(scroll::item_id("0-answer"));
            }
        }
        fn container(&mut self, id: Option<&widget::Id>, bounds: iced::Rectangle) {
            if id == Some(&self.composer) {
                self.editor = Some(bounds);
            }
            if id == Some(&scroll::item_id("0-answer")) {
                self.answer = Some(bounds);
            }
        }
        fn scrollable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: iced::Rectangle,
            _: iced::Rectangle,
            _: iced::Vector,
            _: &mut dyn operation::Scrollable,
        ) {
            if id == Some(&self.transcript) {
                self.viewport = Some(bounds);
            }
        }
    }
    let renderer = crate::app::tests::headless_renderer();
    for width in [280.0_f32, 600.0, 956.0, 1440.0] {
        let mut baseline = None;
        for state in 0..7 {
            let mut items = if state == 0 {
                vec![]
            } else {
                frame_cost::transcript(1)
            };
            if (state == 5 || state == 6)
                && let ItemContent::Text { text, .. } = &mut items.last_mut().unwrap().content
            {
                *text = if state == 5 {
                    "w".repeat(3000)
                } else {
                    format!("```rust\n{}\n```", "long_code_token".repeat(1000))
                };
            }
            let (mut runtime, _handle) = frame_cost::live_runtime(&items);
            if state == 2 {
                Arc::make_mut(&mut runtime.snapshot)
                    .requests
                    .push(chat::Request {
                        kind: chat::RequestKind::Approval,
                        id: "approval".into(),
                        title: "Command approval".into(),
                        description: "Run cargo test".into(),
                        fields: vec![],
                        actions: vec![],
                        subject: None,
                    });
            }
            if state == 3 {
                runtime
                    .opened
                    .edit()
                    .insert(runtime.turns[0].key.clone(), true);
            }
            if state == 4 {
                Arc::make_mut(&mut runtime.snapshot).ready = false;
            }
            let mut element = view_at(&runtime, width.min(super::super::layout::READING_COLUMN));
            let (mut tree, node) = laid_out(&mut element, &renderer, iced::Size::new(width, 700.0));
            let probe = operated(
                &mut element,
                &mut tree,
                &node,
                &renderer,
                Probe {
                    composer: card_control_id(runtime.target.card, "chat-composer-surface"),
                    transcript: card_control_id(runtime.target.card, "chat-transcript"),
                    editor: None,
                    viewport: None,
                    answer: None,
                },
            );
            let editor = probe.editor.expect("composer");
            let viewport = probe.viewport.expect("transcript");
            if state != 0 {
                let answer = probe.answer.expect("answer row");
                assert_eq!(
                    (answer.x, answer.width),
                    (editor.x, editor.width),
                    "transcript rows and composer share the same column in state {state}"
                );
            }
            let column_width = width.min(super::super::layout::READING_COLUMN);
            let geometry = (viewport.x, viewport.width, editor.x, editor.width);
            // The viewport, and so its scrollbar, reaches the pane edges;
            // the column is centered inside it.
            assert_eq!((viewport.x, viewport.width), (0.0, width), "state {state}");
            assert_eq!(
                editor.x,
                (width - column_width) / 2.0 + step::GAP_M,
                "state {state}"
            );
            assert_eq!(
                editor.width,
                column_width - 2.0 * step::GAP_M,
                "state {state}"
            );
            assert_eq!(*baseline.get_or_insert(geometry), geometry, "state {state}");
            // Nothing of the pane lies between the transcript and the
            // composer: a row scrolling down meets the composer's own
            // edge, never a strip of pane drawn over it.
            if state != 2 && state != 4 {
                assert_eq!(
                    viewport.y + viewport.height,
                    editor.y,
                    "the transcript runs on to the composer in state {state} at {width}"
                );
            }
        }
    }
}

#[test]
fn prompt_notice_and_raw_output_share_transcript_selection() {
    use iced::advanced::{layout, widget::Tree};
    let items = frame_cost::transcript(1);
    let (runtime, _handle) = frame_cost::live_runtime(&items);
    let prompt = runtime
        .snapshot
        .items
        .iter()
        .find(|item| item.role == chat::Role::User)
        .expect("accepted user prompt");
    let expected = match &prompt.content {
        ItemContent::Text { text, .. } => text.clone(),
        _ => panic!("fixture prompt must be text"),
    };
    let output = tool_text::ToolText::update(None, "tool output\n", tool_text::Language::Plain);
    let content = widget::column::with_children(vec![
        runtime.prompt_view(prompt),
        transcript_body("Queued message", runtime.target),
        notice_entry(
            "Provider warning",
            runtime.target,
            notice_identity(None, "Provider warning"),
        ),
        output.view(
            crate::settings::SyntaxTheme::Auto,
            None,
            runtime.target,
            None,
        ),
    ]);
    let mut element = selection::transcript(content, runtime.target, None);
    let renderer = crate::app::tests::headless_renderer();
    let mut tree = Tree::new(&element);
    let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, 1200.0));
    let mut node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let text = operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        PlacedProse::default(),
    );
    assert_eq!(
        text.0
            .iter()
            .map(|(text, _)| text.clone())
            .collect::<Vec<_>>(),
        [
            expected.clone(),
            "Queued message".into(),
            "Provider warning".into(),
            "tool output\n".into()
        ]
    );
    let first = text.0.first().unwrap().1;
    let last = text.0.last().unwrap().1;
    let start = iced::Point::new(first.x, first.y + 3.0);
    let end = iced::Point::new(last.x + last.width + 5.0, last.y + last.height + 1.0);
    let copied = drag_copy(
        &mut element,
        &mut tree,
        &mut node,
        &renderer,
        &limits,
        (start, end),
    );
    assert_eq!(
        copied,
        format!("{expected}\n\nQueued message\n\nProvider warning\n\ntool output\n")
    );
}

#[test]
fn forgetting_a_conversation_releases_catalog_and_selection_contexts() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&frame_cost::transcript(1));
    let (catalog, _) = runtime.selection_document();
    let backing = Arc::downgrade(&catalog);
    assert!(catalog.retained_plain_bytes() > 0);
    drop(catalog);
    runtime.forget_transcript();
    assert!(runtime.selection_document.borrow().is_empty());
    assert!(runtime.selection_bookmarks.borrow().is_empty());
    assert!(
        backing.upgrade().is_none(),
        "no orphan logical plaintext owner survives reset"
    );
}

#[test]
fn notice_projection_keeps_exact_visible_newlines() {
    for body in ["short", "short\n", "short\n\n"] {
        assert_eq!(visible_notice_body(body, false), body);
        assert_eq!(visible_notice_body(body, true), body);
    }
    let long = "line\n".repeat(NOTICE_LINES + 1);
    assert_eq!(
        visible_notice_body(&long, false),
        ["line"; NOTICE_LINES].join("\n")
    );
    assert_eq!(visible_notice_body(&long, true), long);
}

#[test]
fn failure_catalog_keeps_visible_turn_order_and_duplicate_messages_distinct() {
    let items: Vec<_> = frame_cost::transcript(2)
        .into_iter()
        .filter(|item| item.role == chat::Role::User || item.id.ends_with("-answer"))
        .collect();
    let (mut runtime, _handle) = frame_cost::live_runtime(&items);
    assert_eq!(runtime.turns.len(), 2);
    let first = runtime.turns[0].key.clone();
    let second = runtime.turns[1].key.clone();
    let raw = format!(
        "Repeated failure\n{}\nHIDDEN_DIAGNOSTIC_END",
        "original raw bytes ".repeat(8192)
    );
    runtime.failures = [&first, &second]
        .map(|key| failure::Note {
            message: Some(key.clone()),
            after: Some(key.clone()),
            text: raw.clone(),
        })
        .into();
    runtime.error = Some("Current failure".into());
    runtime.refresh_failure_ui();
    let keys: Vec<_> = runtime
        .failure_ui
        .incidents
        .iter()
        .map(|incident| incident.key.clone())
        .collect();
    assert_eq!(
        keys.len(),
        3,
        "different prompt scopes retain distinct incidents"
    );
    let (collapsed, _) = runtime.selection_document();
    assert!(
        !collapsed
            .search_blocks()
            .iter()
            .any(|(_, text)| text.contains("Repeated failure") || text.contains("Current failure"))
    );
    for key in &keys {
        runtime.failure_ui.expanded.edit().insert(key.clone());
        runtime.cache_failure_preview(key);
    }
    let (catalog, _) = runtime.selection_document();
    let blocks = catalog.search_blocks();
    let position = |identity| {
        blocks
            .iter()
            .position(|(candidate, _)| *candidate == identity)
            .unwrap()
    };
    let first_notice = position(failure::diagnostic_preview_identity(&keys[0]));
    let second_notice = position(failure::diagnostic_preview_identity(&keys[1]));
    let second_prompt = &items[runtime.turns[1].prompt[0]];
    assert!(first_notice < position(selection::logical_identity(&second_prompt.id, &[2])));
    assert!(second_notice > first_notice);
    assert_eq!(blocks.last().unwrap().1.as_ref(), "Current failure");
    assert_eq!(blocks[first_notice].1.len(), 8192);
    assert_eq!(blocks[second_notice].1.len(), 8192);
    assert!(
        !blocks
            .iter()
            .any(|(_, text)| text.contains("HIDDEN_DIAGNOSTIC_END"))
    );
    assert_eq!(
        runtime.failure_details(&keys[0]).as_deref(),
        Some(raw.as_str())
    );
    assert_eq!(
        runtime.failure_details(&keys[1]).as_deref(),
        Some(raw.as_str())
    );
    // A same-anchor source replacement must retire the old preview and
    // its catalog identity, rather than keep invisible original bytes.
    runtime.failures[0].text = "Replacement failure at the original first prompt".into();
    runtime.refresh_failure_ui();
    let (replacement, _) = runtime.selection_document();
    assert!(
        replacement
            .text(failure::diagnostic_preview_identity(&keys[0]))
            .is_none()
    );
    assert_eq!(
        replacement
            .text(failure::diagnostic_preview_identity(&keys[1]))
            .unwrap()
            .len(),
        8192
    );
    assert!(
        runtime
            .failure_ui
            .incidents
            .iter()
            .any(|incident| incident.anchor.as_ref() == Some(&first)
                && runtime.failure_details(&incident.key).as_deref()
                    == Some(runtime.failures[0].text.as_str()))
    );
}

fn web_search_selection_fixture() -> (Runtime, Arc<ClientHandle>, chat::Item, String) {
    let query = "search query";
    let title = "Search title";
    let url = "https://example.test/source#L22";
    let snippet = format!(
        "{}WEB_SEARCH_FIND_NEEDLE",
        "literal α é excerpt ".repeat(2000)
    );
    assert!(
        query.len() + title.len() + url.len() + snippet.len() < 64 * 1024,
        "public stored metadata fixture remains below the Store shrink threshold"
    );
    let item = chat::Item {
        id: "web-search".into(),
        role: chat::Role::Assistant,
        content: ItemContent::WebSearch {
            query: query.into(),
            results: vec![chat::SearchResult {
                title: title.into(),
                url: url.into(),
                snippet: snippet.clone(),
            }],
        },
        at: None,
        started_at: None,
    };
    let expected = [query, title, url, snippet.as_str()].join("\n\n");
    let (runtime, handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
    (runtime, handle, item, expected)
}

fn copy_web_search_native(select_all: bool) {
    use iced::advanced::{layout, widget::Tree};
    let (runtime, _handle, item, expected) = web_search_selection_fixture();
    let target = runtime.target;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    drop(app.handle_chat_ui(Action::Toggle(target, item.id.clone().into())));
    preparation::drain_fixture(app.chat_runtime_mut(target).unwrap());
    let runtime = app.chat_runtime_mut(target).unwrap();
    let key = runtime.turns[0].key.clone();
    runtime.opened.edit().insert(key, true);
    let (catalog, bookmark) = runtime.selection_document();
    let canonical = runtime
        .snapshot
        .items
        .iter()
        .find(|source| source.id == item.id)
        .unwrap();
    let content = runtime.step_detail(
        canonical,
        &runtime.cache[&item.id],
        design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT),
    );
    let mut element = selection::transcript_catalogued(content, target, None, catalog, bookmark);
    let renderer = crate::app::tests::headless_renderer();
    let mut tree = Tree::new(&element);
    let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, 100_000.0));
    let _ = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    runtime.cache[&item.id].flow_cache.complete_fixture();
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let bounds = operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        PlacedProse::default(),
    );
    assert_eq!(bounds.0.first().unwrap().0, "search query");
    assert!(
        bounds
            .0
            .last()
            .unwrap()
            .0
            .ends_with("WEB_SEARCH_FIND_NEEDLE")
    );
    let first = bounds.0.first().unwrap().1;
    let last = bounds.0.last().unwrap().1;
    let start = iced::Point::new(first.x, first.y + 3.0);
    let end = if select_all {
        start
    } else {
        iced::Point::new(last.x + last.width + 5.0, last.y + last.height + 1.0)
    };
    let mut events = vec![(
        iced::Event::Mouse(iced::mouse::Event::ButtonPressed(iced::mouse::Button::Left)),
        start,
    )];
    if !select_all {
        events.push((
            iced::Event::Mouse(iced::mouse::Event::CursorMoved { position: end }),
            end,
        ));
    }
    events.push((
        iced::Event::Mouse(iced::mouse::Event::ButtonReleased(
            iced::mouse::Button::Left,
        )),
        end,
    ));
    for key in if select_all {
        vec!["a", "c"]
    } else {
        vec!["c"]
    } {
        events.push((command(key), end));
    }
    let viewport = iced::Rectangle::with_size(iced::Size::new(600.0, 100_000.0));
    let mut clipboard = ClipboardText::default();
    for (event, point) in events {
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &event,
            iced::advanced::Layout::new(&node),
            iced::mouse::Cursor::Available(point),
            &renderer,
            &mut clipboard,
            &mut iced::advanced::Shell::new(&mut messages),
            &viewport,
        );
    }
    assert_eq!(
        clipboard.0, expected,
        "actual native WebSearch selection copies query/title/URL/snippet in visible source order through the Runtime Catalog"
    );
}

#[test]
fn native_web_search_ctrl_a_copy_keeps_all_visible_literal_fields() {
    copy_web_search_native(true);
}

#[test]
fn native_web_search_drag_copy_keeps_visible_field_boundaries() {
    copy_web_search_native(false);
}

#[test]
fn actual_web_search_find_indexes_visible_result_snippet() {
    let (runtime, _handle, item, _) = web_search_selection_fixture();
    let target = runtime.target;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    drop(app.handle_chat_ui(Action::Toggle(target, item.id.clone().into())));
    preparation::drain_fixture(app.chat_runtime_mut(target).unwrap());
    drop(find_navigation::find_for_test(
        &mut app,
        target,
        "WEB_SEARCH_FIND_NEEDLE".into(),
    ));
    drop(find_navigation::step_for_test(&mut app, target, true));
    let task = app.resume_current_find(target, false);
    let reply = find_navigation::finish_indexing_for_test(&mut app, task);
    drop(app.handle_chat_ui(reply));
    let hit = app
        .chat_runtime_mut(target)
        .unwrap()
        .find_navigation
        .current_hit();
    assert!(
        hit.is_some_and(|(id, _, _)| id == item.id),
        "actual admitted WebSearch Find locates the visible snippet through its prepared Runtime Catalog"
    );
}

#[test]
fn delivery_failure_icon_requires_an_explicit_command_outcome() {
    for heading in [
        "Background command failed",
        "Background command failed (exit 1)",
        "Wait for logs · failed (exit 101)",
        "Wait for logs · failed (exit 0)",
    ] {
        assert!(delivery_command_failed(heading), "{heading}");
    }
    for heading in [
        "Background command finished",
        "Wait for logs · finished",
        "Build failed while testing",
        "Message from tester: failed",
        "casmi GPU jobs finishing",
    ] {
        assert!(!delivery_command_failed(heading), "{heading}");
    }
}

#[test]
fn cli_spawn_step_stays_one_row_and_discloses_its_launch_at_narrow_width() {
    use iced::advanced::{layout, widget::Tree};
    let item = chat::Item {
        id: "spawn-reviewer".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Command {
            label: String::new(),
            command: format!(
                "cagents agent spawn --name reviewer '{}'",
                "Review the build carefully. ".repeat(30)
            ),
            working_directory: "/project".into(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: Some(20),
            output: format!(
                "Accepted agent 1a2b3c4d run 5e6f7a8b\nIn channel \"casmi review\" ({})",
                crate::model::ChannelId::new()
            ),
        },
        started_at: None,
        at: None,
    };
    let (mut runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
    let renderer = crate::app::tests::headless_renderer();
    let settings = design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT);
    let mut catalog = selection::Source::default();
    runtime.selection_item(&mut catalog, &item, turn::Slot::Card, false);
    assert_eq!(catalog.build(None).retained_plain_bytes(), 0);
    for width in [280.0, 900.0] {
        let cached = &runtime.cache[&item.id];
        let coordinated = cached
            .coordination
            .as_deref()
            .expect("recognized CLI spawn");
        let mut closed = runtime.coordination_card(&item, cached, coordinated, settings);
        let mut tree = Tree::new(&closed);
        let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, 2000.0));
        let node = closed.as_widget_mut().layout(&mut tree, &renderer, &limits);
        let size = node.size();
        let accessible = closed.as_widget().a11y_nodes(
            iced::advanced::Layout::new(&node),
            &tree,
            iced::mouse::Cursor::Unavailable,
        );
        let buttons: Vec<_> = a11y_nodes(&accessible)
            .filter(|node| {
                node.node().role() == iced_accessibility::accesskit::Role::Button
                    && node
                        .node()
                        .label()
                        .is_some_and(|label| label.contains("Started reviewer"))
            })
            .collect();
        assert_eq!(
            buttons.len(),
            1,
            "the step is one row, which opens to its launch as a step's does"
        );
        let bounds = buttons[0].node().bounds().unwrap();
        assert!(
            bounds.x1 - bounds.x0 > width as f64 - 20.0,
            "the whole row is the keyboard target"
        );
        assert!(
            size.width <= width && size.height < 60.0,
            "compact spawn: {size:?}"
        );
    }
    runtime.expanded.edit().insert(item.id.clone());
    let mut catalog = selection::Source::default();
    runtime.selection_item(&mut catalog, &item, turn::Slot::Card, true);
    assert!(catalog.build(None).retained_plain_bytes() > 0);
    let cached = &runtime.cache[&item.id];
    let mut open = runtime.coordination_card(
        &item,
        cached,
        cached.coordination.as_deref().unwrap(),
        settings,
    );
    let mut tree = Tree::new(&open);
    let node = open.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, iced::Size::new(280.0, 4000.0)),
    );
    let size = node.size();
    assert!(size.height > 60.0, "expanded launch details: {size:?}");
    // The agent it started opens from its detail.
    let accessible = open.as_widget().a11y_nodes(
        iced::advanced::Layout::new(&node),
        &tree,
        iced::mouse::Cursor::Unavailable,
    );
    assert_eq!(
        a11y_nodes(&accessible)
            .filter(|node| {
                node.node().role() == iced_accessibility::accesskit::Role::Button
                    && node.node().label() == Some("Open reviewer")
            })
            .count(),
        1,
        "the started agent opens from the detail"
    );
    assert!(
        size.width <= 280.0,
        "expanded launch fits the pane: {size:?}"
    );
}

/// #8210: in a command that sent several messages, each row opens its own
/// message under itself, and the command they share - which repeats the
/// messages and says how they went by their IDs - stays folded at the
/// card's foot until asked for.
#[test]
fn each_step_of_a_multi_message_card_opens_its_own_detail_and_the_call_folds() {
    let item = chat::Item {
        id: "multi".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Command {
            label: String::new(),
            command: "cagents send docs-review 'Rebase when you are ready.'\n\
                      cagents send perf-audit 'The frame-cost fix is in.'"
                .into(),
            working_directory: "/project".into(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: Some(20),
            output: "Sent 24aaf6b8 to session 5b1e0c2a \"docs-review\"; it arrives as soon \
                     as that conversation is idle\nSent 9c0ffee1 to session 7c3d9e41 \
                     \"perf-audit\"; it arrives as soon as that conversation is idle"
                .into(),
        },
        started_at: None,
        at: None,
    };
    let (runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
    let target = runtime.target;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    let press = |app: &mut Cagents, part: &str| {
        drop(app.handle_chat_ui(Action::Unfold(target, "multi".into(), part.into())));
        let runtime = app.chat_runtime_mut(target).unwrap();
        preparation::drain_fixture(runtime);
    };
    let disclosure = |runtime: &Runtime| {
        let cached = &runtime.cache[&item.id];
        runtime.card_disclosure(&item, cached.coordination.as_deref().expect("a card"))
    };
    let selectable = |runtime: &Runtime| {
        let mut catalog = selection::Source::default();
        runtime.selection_item(&mut catalog, &item, turn::Slot::Card, true);
        catalog
            .build(None)
            .search_blocks()
            .into_iter()
            .map(|(_, text)| text.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert_eq!(
        disclosure(app.chat_runtime_mut(target).unwrap()),
        [false, false, false]
    );
    // The second row opens the second message, and only it, which opens
    // the item's detail as a one-step card's row does.
    press(&mut app, "1/open");
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(disclosure(runtime), [false, true, false]);
    assert!(runtime.row_expanded(&item));
    // Multi-step cards label their shared command fold explicitly so it does
    // not read as belonging only to the last step row.
    let cached = &runtime.cache[&item.id];
    let settings = design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT);
    let mut card = runtime.coordination_card(
        &item,
        cached,
        cached.coordination.as_deref().expect("a card"),
        settings,
    );
    let mut tree = iced::advanced::widget::Tree::new(&card);
    let renderer = crate::app::tests::headless_renderer();
    let limits =
        iced::advanced::layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, 2000.0));
    let node = card.as_widget_mut().layout(&mut tree, &renderer, &limits);
    let accessible = card.as_widget().a11y_nodes(
        iced::advanced::Layout::new(&node),
        &tree,
        iced::mouse::Cursor::Unavailable,
    );
    assert!(
        a11y_nodes(&accessible).any(|node| {
            node.node().role() == iced_accessibility::accesskit::Role::Button
                && node.node().label() == Some("Shared command")
        }),
        "multi-step card fold should be labeled 'Shared command'"
    );
    assert!(
        !a11y_nodes(&accessible).any(|node| {
            node.node().role() == iced_accessibility::accesskit::Role::Button
                && node.node().label() == Some("Command")
        }),
        "multi-step card fold must not use the single-step 'Command' label"
    );
    let open = selectable(runtime);
    assert!(open.contains("The frame-cost fix is in."), "{open}");
    assert!(!open.contains("Rebase when you are ready."), "{open}");
    assert!(
        !open.contains("9c0ffee1"),
        "no transport IDs by default: {open}"
    );
    // The command opens on request, once for the card, prepared to read.
    press(&mut app, "call");
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(disclosure(runtime), [false, true, true]);
    assert!(selectable(runtime).contains("9c0ffee1"));
    // Closing the last open step closes the item's detail, call and all.
    press(&mut app, "1/open");
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(disclosure(runtime), [false, false, false]);
    assert!(!runtime.row_expanded(&item));
}

#[test]
fn multistep_card_detail_stays_prepared_across_external_item_toggle() {
    let item = chat::Item {
        id: "multi-drift".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Command {
            label: String::new(),
            command: "cagents send docs-review 'Rebase when you are ready.'\n\
                      cagents send perf-audit 'The frame-cost fix is in.'"
                .into(),
            working_directory: "/project".into(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: Some(20),
            output: "Sent 24aaf6b8 to session 5b1e0c2a \"docs-review\"; it arrives as soon \
                     as that conversation is idle\nSent 9c0ffee1 to session 7c3d9e41 \
                     \"perf-audit\"; it arrives as soon as that conversation is idle"
                .into(),
        },
        started_at: None,
        at: None,
    };
    let (runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
    let target = runtime.target;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));

    // Open step 1 and the shared call fold.
    drop(app.handle_chat_ui(Action::Unfold(
        target,
        "multi-drift".into(),
        "1/open".into(),
    )));
    drop(app.handle_chat_ui(Action::Unfold(target, "multi-drift".into(), "call".into())));
    // An unrelated item-level Toggle (e.g. from group/turn expansion) must not
    // drop the prepared raw call text while a step remains open.
    drop(app.handle_chat_ui(Action::Toggle(target, "multi-drift".into())));
    let runtime = app.chat_runtime_mut(target).unwrap();
    preparation::drain_fixture(runtime);
    assert!(runtime.row_expanded(&item));
    let cached = &runtime.cache[&item.id];
    assert!(runtime.has_raw_detail(&item, cached));
    assert!(
        cached
            .tool_output
            .as_ref()
            .is_some_and(|out| out.text.contains("9c0ffee1")),
        "shared call output must remain prepared while step 1 is open"
    );
}

/// A selection and Find take from an opened call what its detail draws, and
/// not the parts it leaves out as already said or meant only for the model.
#[test]
fn an_opened_call_selects_only_what_it_draws() {
    use chat::ToolStatus::{Failed, Succeeded};
    let question = r#"{"questions":[{"question":"Which port?","options":[{"label":"8080"}]}]}"#;
    let plan = r##"{"plan":"# Retry uploads"}"##;
    let states = r#"{"thread-a":{"status":{"type":"completed"},"message":"Docs checked"}}"#;
    for (provider, name, input, output, status, drawn) in [
        (
            Provider::Claude,
            "AskUserQuestion",
            question,
            "Which port? 8080",
            Succeeded,
            (false, true),
        ),
        (
            Provider::Claude,
            "AskUserQuestion",
            question,
            "Skipped",
            Succeeded,
            (true, true),
        ),
        (
            Provider::Claude,
            "ExitPlanMode",
            plan,
            "Approved · auto-accept edits",
            Succeeded,
            (false, false),
        ),
        (
            Provider::Claude,
            "ExitPlanMode",
            plan,
            "You are not in plan mode.",
            Failed,
            (false, true),
        ),
        (
            Provider::Claude,
            "EnterPlanMode",
            "{}",
            "Entered plan mode. Explore the codebase first.",
            Succeeded,
            (false, false),
        ),
        (
            Provider::Claude,
            "EnterPlanMode",
            "{}",
            "Plan mode is unavailable.",
            Failed,
            (false, true),
        ),
        (
            Provider::Codex,
            "wait",
            r#"{"timeout_ms":5000}"#,
            states,
            Succeeded,
            (true, false),
        ),
    ] {
        let item = chat::Item {
            id: "call".into(),
            role: chat::Role::Assistant,
            content: ItemContent::Tool {
                name: name.into(),
                input: input.into(),
                output: output.into(),
                status,
            },
            started_at: None,
            at: None,
        };
        let (runtime, _handle) = frame_cost::live_runtime_of(provider, std::slice::from_ref(&item));
        let target = runtime.target;
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.cards
            .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
        // The row, and the call a card keeps folded beneath it.
        drop(app.handle_chat_ui(Action::Toggle(target, "call".into())));
        drop(app.handle_chat_ui(Action::Unfold(target, "call".into(), "call".into())));
        let runtime = app.chat_runtime_mut(target).unwrap();
        preparation::drain_fixture(runtime);
        assert!(runtime.row_expanded(&item));
        let cached = &runtime.cache[&item.id];
        assert!(cached.tool_input.is_some() && cached.tool_output.is_some());
        let mut catalog = selection::Source::default();
        runtime.selection_item(&mut catalog, &item, turn::Slot::Card, true);
        let blocks = catalog.build(None).search_blocks();
        let holds = |path: u32| {
            let identity = selection::logical_identity(&item.id, &[path]);
            blocks.iter().any(|(block, _)| *block == identity)
        };
        assert_eq!((holds(4), holds(5)), drawn, "{name}: {output}");
    }
}

#[test]
fn report_outcomes_require_a_canonical_task_heading() {
    for (heading, title, outcome) in [
        ("Agent \"Review\" failed", "Agent \"Review\"", "failed"),
        ("Agent \"Review\" finished", "Agent \"Review\"", "finished"),
        (
            "Workflow \"Build\" was stopped",
            "Workflow \"Build\"",
            "was stopped",
        ),
    ] {
        assert_eq!(delivery_report_outcome("", heading), Some((title, outcome)));
        assert_eq!(delivery_report_outcome("Teammate", heading), None);
    }
    for heading in [
        "Build failed while testing",
        "Message from tester: failed",
        "Agent failed to start",
    ] {
        assert_eq!(delivery_report_outcome("", heading), None);
    }
}

#[test]
fn an_agent_report_names_its_child_in_plain_words() {
    let title = "Agent \"Fix `parse_args` in **cli.rs**\"";
    let mut heading = format!("{title} reported finished · now waiting\nRead `cli.rs`.");
    assert_eq!(
        delivery_report_name(title, &mut heading).as_deref(),
        Some("Fix parse_args in cli.rs")
    );
    assert_eq!(
        heading,
        "Agent \"Fix parse_args in cli.rs\" reported finished · now waiting\nRead `cli.rs`."
    );

    let title = "Agent Check the [release notes](docs/RELEASE.md)";
    let mut heading = format!("{title} failed");
    assert_eq!(
        delivery_report_name(title, &mut heading).as_deref(),
        Some("Check the release notes")
    );
    assert_eq!(heading, "Agent Check the release notes failed");
}

/// An agent's report or notice says how the agent stands now, as its row and
/// tab do, so that one saying it finished never sits beside a row saying it
/// still waits; and only a failed agent's is marked as an error.
#[test]
fn an_agents_report_says_how_the_agent_stands_now() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let mut agent = native_child_fixture();
    agent.id = "toolu_review".into();
    agent.status = chat::ToolStatus::Waiting;
    agent.items = vec![
        chat::Item {
            id: "check".into(),
            role: chat::Role::Assistant,
            content: ItemContent::Command {
                label: "Run the restart check".into(),
                command: "scripts/restart-check".into(),
                working_directory: String::new(),
                action: chat::CommandAction::Run,
                status: chat::ToolStatus::Running,
                exit_code: None,
                duration_ms: None,
                output: String::new(),
            },
            started_at: None,
            at: None,
        }
        .into(),
    ];
    Arc::make_mut(&mut runtime.snapshot).subagents = vec![agent];
    runtime.agent_work.observe(&runtime.snapshot.subagents);
    // The notice names the agent by the task ID its provider gave it.
    runtime.agent_addresses = Arc::new([("a-review".to_owned(), "toolu_review".to_owned())].into());
    let heading = "Agent \"Review restart safety\" finished\nThe check is still running.";
    let first = heading.lines().next().unwrap();
    let read = |runtime: &Runtime, kind, sender: &str| {
        runtime.delivery_outcome(kind, false, false, "", sender, first, heading)
    };
    for kind in [chat::DeliveryKind::Notice, chat::DeliveryKind::Report] {
        let waiting = read(&runtime, kind, "a-review");
        assert_eq!(waiting.title, "Agent \"Review restart safety\"");
        assert_eq!(
            waiting.outcome.as_deref(),
            Some("waiting on scripts/restart-check")
        );
        assert!(!waiting.failed);
        // Beside its time, the mark of waiting on its own work, and what
        // that is, after the name as every row's words are: lowercase.
        assert_eq!(
            waiting.mark,
            Some(disclosure::Mark::WaitingOnBackgroundWork)
        );
        assert_eq!(
            waiting.detail.as_deref(),
            Some("waiting on scripts/restart-check")
        );
        // Its tooltip and accessible name keep what the report said.
        assert_eq!(
            waiting.heading,
            "Agent \"Review restart safety\" reported finished · now waiting on \
             scripts/restart-check\nThe check is still running."
        );
    }
    let set = |runtime: &mut Runtime, status| {
        Arc::make_mut(&mut runtime.snapshot).subagents[0].status = status;
        runtime.agent_work.observe(&runtime.snapshot.subagents);
    };
    set(&mut runtime, chat::ToolStatus::Failed);
    let failed = read(&runtime, chat::DeliveryKind::Report, "a-review");
    assert_eq!(failed.outcome.as_deref(), Some("failed"));
    assert!(failed.failed);
    assert_eq!(failed.glyph, Icon::Error);
    // Marked once, at the leading edge.
    assert_eq!((failed.mark, failed.detail.as_deref()), (None, None));
    // Run again and finished, its earlier failure no longer reads as its state.
    set(&mut runtime, chat::ToolStatus::Succeeded);
    let finished = read(&runtime, chat::DeliveryKind::Report, "a-review");
    assert_eq!(finished.outcome.as_deref(), Some("finished"));
    assert!(!finished.failed);
    assert_eq!(finished.glyph, Icon::Chat);
    assert_eq!(finished.mark, Some(disclosure::Mark::Finished));
    // A report agreeing with how the agent stands says it once.
    assert_eq!(
        finished.heading,
        "Agent \"Review restart safety\" finished\nThe check is still running."
    );
    // One whose agent was resumed after it failed keeps the failure in its
    // tooltip, while its badge says how the agent stands now.
    let failure = "Agent \"Review restart safety\" failed";
    let resumed = runtime.delivery_outcome(
        chat::DeliveryKind::Report,
        false,
        false,
        "",
        "a-review",
        failure,
        failure,
    );
    assert_eq!(resumed.outcome.as_deref(), Some("finished"));
    assert!(!resumed.failed);
    assert_eq!(
        resumed.heading,
        "Agent \"Review restart safety\" reported failed · now finished"
    );
    set(&mut runtime, chat::ToolStatus::Stopped);
    let stop = "Agent \"Review restart safety\" was stopped";
    let stopped = runtime.delivery_outcome(
        chat::DeliveryKind::Notice,
        false,
        false,
        "",
        "a-review",
        stop,
        stop,
    );
    assert_eq!(stopped.outcome.as_deref(), Some("stopped"));
    assert_eq!(stopped.heading, "Agent \"Review restart safety\" stopped");
    // A report keeps its kind's glyph, and marks the stop beside its time,
    // where every row marks how its work stands.
    assert_eq!(stopped.glyph, Icon::Chat);
    assert_eq!(stopped.mark, Some(disclosure::Mark::Stopped));
    // Resumed after it was stopped, the notice keeps its own words.
    Arc::make_mut(&mut runtime.snapshot).subagents[0].status = chat::ToolStatus::Running;
    runtime.agent_work.observe(&runtime.snapshot.subagents);
    let resumed = runtime.delivery_outcome(
        chat::DeliveryKind::Notice,
        false,
        false,
        "",
        "a-review",
        stop,
        stop,
    );
    assert_eq!(resumed.outcome.as_deref(), Some("working"));
    assert_eq!(
        resumed.heading,
        "Agent \"Review restart safety\" was stopped · now working"
    );
    // A monitor's event is not the agent's report, whatever it says.
    let event = runtime.delivery_outcome(
        chat::DeliveryKind::Notice,
        true,
        false,
        "",
        "a-review",
        stop,
        stop,
    );
    assert_eq!(event.outcome, None);
    // Where a turn was stopped is marked as other stopped work is, not with
    // the Stop control's glyph.
    let marker = runtime.delivery_outcome(
        chat::DeliveryKind::Notice,
        false,
        true,
        "",
        "",
        chat::STOPPED_NOTICE,
        chat::STOPPED_NOTICE,
    );
    assert_eq!(marker.glyph, Icon::Ended);
    assert_eq!(event.heading, stop);
    // An agent this conversation doesn't list keeps the heading's own word.
    let unknown = read(&runtime, chat::DeliveryKind::Report, "a-other");
    assert_eq!(unknown.outcome.as_deref(), Some("finished"));
    assert_eq!(unknown.heading, heading);
    // A background command's notice keeps its own outcome.
    let command = "Run the restart check · failed (exit 1)";
    let notice = runtime.delivery_outcome(
        chat::DeliveryKind::Notice,
        false,
        false,
        "",
        "brestart",
        command,
        command,
    );
    assert_eq!(notice.outcome.as_deref(), Some("failed (exit 1)"));
    assert!(notice.failed);
    // Its failure is the leading glyph's to mark; its exit status stays.
    assert_eq!(
        (notice.mark, notice.detail.as_deref()),
        (None, Some("exit 1"))
    );
}

/// An agent's time runs from its first step to its last, and to now while
/// it works or waits on its own work; one without times has none.
#[test]
fn an_agents_time_counts_while_it_works_and_stops_when_it_ends() {
    let step = |started_at, at| {
        Arc::new(chat::Item {
            id: format!("step-{at:?}"),
            role: chat::Role::Assistant,
            content: ItemContent::Text {
                text: "work".into(),
                thinking: false,
                phase: Default::default(),
            },
            started_at,
            at,
        })
    };
    let mut agent = native_child_fixture();
    agent.items = vec![step(Some(1_000), Some(2_000)), step(None, Some(65_000))];
    agent.status = chat::ToolStatus::Succeeded;
    assert_eq!(agent_elapsed_ms(&agent, Some(900_000)), Some(64_000));
    for live in [chat::ToolStatus::Running, chat::ToolStatus::Waiting] {
        agent.status = live;
        assert_eq!(agent_elapsed_ms(&agent, Some(91_000)), Some(90_000));
        assert_eq!(agent_elapsed_ms(&agent, None), None);
    }
    agent.items = vec![step(None, None)];
    agent.status = chat::ToolStatus::Succeeded;
    assert_eq!(agent_elapsed_ms(&agent, Some(91_000)), None);
}

/// A drawn report is redrawn when its agent's state, or what it waits on,
/// changes, and when the conversation learns which agent its sender names;
/// it stays put through changes to other agents. A command's notice tracks
/// neither.
#[test]
fn a_reports_row_tracks_its_agent_and_nothing_else() {
    let delivery = |id: &str, summary: &str, sender: &str| chat::Item {
        id: id.into(),
        role: chat::Role::User,
        content: ItemContent::Delivery {
            kind: chat::DeliveryKind::Report,
            from: String::new(),
            sender: sender.into(),
            summary: summary.into(),
            body: "The check is still running.".into(),
        },
        started_at: Some(1000),
        at: Some(1000),
    };
    let items = vec![
        delivery(
            "report",
            "Agent \"Review restart safety\" finished",
            "a-review",
        ),
        delivery("command", "Run the restart check · finished", "brestart"),
    ];
    let (mut runtime, _handle) = frame_cost::live_runtime(&items);
    let agent = |id: &str| chat::Subagent {
        id: id.into(),
        status: chat::ToolStatus::Running,
        ..native_child_fixture()
    };
    Arc::make_mut(&mut runtime.snapshot).subagents = vec![agent("toolu_review"), agent("other")];
    runtime.agent_addresses = Arc::new([("a-review".to_owned(), "toolu_review".to_owned())].into());
    let (report, command) = (0, 1);
    let print = |runtime: &Runtime, index: usize| {
        use std::hash::Hasher;
        let mut hasher = crate::fingerprint::hasher();
        let cached = runtime.cache.get(&runtime.snapshot.items[index].id);
        runtime.hash_turn_item(index, cached, None, &mut hasher);
        hasher.finish()
    };
    let change = |runtime: &mut Runtime, edit: &dyn Fn(&mut Vec<chat::Subagent>)| {
        let before = (print(runtime, report), print(runtime, command));
        edit(&mut Arc::make_mut(&mut runtime.snapshot).subagents);
        runtime.agent_work.observe(&runtime.snapshot.subagents);
        let after = (print(runtime, report), print(runtime, command));
        assert_eq!(before.1, after.1, "a command's notice tracks no agent");
        before.0 != after.0
    };
    assert!(!change(&mut runtime, &|_| {}), "nothing changed");
    assert!(
        !change(&mut runtime, &|agents| agents[1].status =
            chat::ToolStatus::Failed),
        "another agent's state is not this report's"
    );
    assert!(change(&mut runtime, &|agents| agents[0].status =
        chat::ToolStatus::Waiting));
    assert!(change(&mut runtime, &|agents| {
        agents[0].items = vec![
            chat::Item {
                id: "check".into(),
                role: chat::Role::Assistant,
                content: ItemContent::Command {
                    label: String::new(),
                    command: "scripts/restart-check".into(),
                    working_directory: String::new(),
                    action: chat::CommandAction::Run,
                    status: chat::ToolStatus::Running,
                    exit_code: None,
                    duration_ms: None,
                    output: String::new(),
                },
                started_at: None,
                at: None,
            }
            .into(),
        ];
    }));
    assert!(change(&mut runtime, &|agents| agents[0].status =
        chat::ToolStatus::Succeeded));
    // Learning which agent a sender names redraws only what it names.
    let before = (print(&runtime, report), print(&runtime, command));
    runtime.agent_addresses = Arc::new([("a-review".to_owned(), "other".to_owned())].into());
    assert_ne!(before.0, print(&runtime, report));
    assert_eq!(before.1, print(&runtime, command));
}

#[test]
fn delivery_details_are_closed_at_narrow_width_and_preserve_literal_output() {
    use iced::advanced::{layout, widget::Tree};
    let mut item = frame_cost::transcript(1).remove(0);
    item.id = "background-delivery".into();
    item.content = ItemContent::Delivery {
        kind: chat::DeliveryKind::Notice,
        from: String::new(),
        sender: "command-task".into(),
        summary: format!("{} · finished", "Wait for k-gather logs ".repeat(20)),
        body: "cd /fixture/logs && cat < input.log > output.log".into(),
    };
    let (mut runtime, _handle) = frame_cost::live_runtime(&[item]);
    let item = runtime.snapshot.items[0].clone();
    let renderer = crate::app::tests::headless_renderer();
    let settings = design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT);
    let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(280.0, 1000.0));
    let mut closed = runtime.delivery_view(&item, &runtime.cache[&item.id], settings);
    let mut tree = Tree::new(&closed);
    let node = closed.as_widget_mut().layout(&mut tree, &renderer, &limits);
    assert!(node.size().width <= 280.0);
    assert!(
        node.size().height < 60.0,
        "long heading remains one row: {:?}",
        node.size()
    );
    let closed_height = node.size().height;
    let mut catalog = selection::Source::default();
    runtime.selection_item(&mut catalog, &item, turn::Slot::Prose, false);
    assert_eq!(
        catalog.build(None).retained_plain_bytes(),
        0,
        "closed details cannot be selected"
    );
    runtime.expanded.edit().insert(item.id.clone());
    let mut open = runtime.delivery_view(&item, &runtime.cache[&item.id], settings);
    let mut tree = Tree::new(&open);
    let node = open.as_widget_mut().layout(&mut tree, &renderer, &limits);
    assert!(
        node.size().height > closed_height,
        "disclosure reveals command"
    );
    let mut catalog = selection::Source::default();
    runtime.selection_item(&mut catalog, &item, turn::Slot::Prose, true);
    assert!(
        catalog.build(None).retained_plain_bytes() > 0,
        "open literal output is selectable"
    );
}

/// The row about what a project would pay with has one button, without being
/// opened, where there is something to use.
#[test]
fn a_projects_key_can_be_used_from_its_row() {
    use iced::advanced::{Layout, layout, widget::Tree};
    let mut item = frame_cost::transcript(1).remove(0);
    item.id = "cagents-project-payer".into();
    let renderer = crate::app::tests::headless_renderer();
    let settings = design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT);
    let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, 1000.0));
    let entry = "ANTHROPIC_API_KEY from .claude/settings.json";
    let mut heights = Vec::new();
    for sender in [String::new(), format!("/fixture/project\n{entry}")] {
        let offers = !sender.is_empty();
        item.content = ItemContent::Delivery {
            kind: chat::DeliveryKind::Notice,
            from: String::new(),
            sender,
            summary: format!("{entry} isn’t used"),
            body: "This chat runs on the account you chose.".into(),
        };
        let (runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
        let item = &runtime.snapshot.items[0];
        let mut view = runtime.delivery_view(item, &runtime.cache[&item.id], settings);
        let mut tree = Tree::new(&view);
        let node = view.as_widget_mut().layout(&mut tree, &renderer, &limits);
        heights.push(node.size().height);
        if !offers {
            continue;
        }
        let layout = Layout::new(&node);
        let button = layout.children().next().unwrap().children().last().unwrap();
        let mut messages = Vec::new();
        click(
            &mut view,
            &mut tree,
            layout,
            &renderer,
            iced::mouse::Cursor::Available(button.bounds().center()),
            &layout.bounds(),
            &mut messages,
        );
        let [Message::ChatUi(Action::UseProjectPayer(project, used))] = &messages[..] else {
            panic!("the button wasn't pressed: {messages:?}");
        };
        assert_eq!((&**project, &**used), ("/fixture/project", entry));
    }
    assert!(heights[0] < heights[1], "{heights:?}");
}

#[test]
fn monitor_event_output_remains_visible_and_selectable_without_expanding() {
    use iced::advanced::{layout, widget::Tree};
    let mut item = frame_cost::transcript(1).remove(0);
    item.id = "monitor-delivery".into();
    item.content = ItemContent::Delivery {
        kind: chat::DeliveryKind::Notice,
        from: String::new(),
        sender: "monitor-task".into(),
        summary: "Monitor event: \"casmi GPU jobs finishing\"".into(),
        body: "k-gather-1 done: 1 failed, 3 passed in 28.96s\nx < y && y > z".into(),
    };
    let (runtime, _handle) = frame_cost::live_runtime(&[item]);
    let item = &runtime.snapshot.items[0];
    let settings = design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT);
    let mut view = runtime.delivery_view(item, &runtime.cache[&item.id], settings);
    let mut tree = Tree::new(&view);
    let renderer = crate::app::tests::headless_renderer();
    let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, 1000.0));
    let node = view.as_widget_mut().layout(&mut tree, &renderer, &limits);
    assert!(
        node.size().height > 40.0,
        "monitor event output stays visible"
    );
    let mut catalog = selection::Source::default();
    runtime.selection_item(&mut catalog, item, turn::Slot::Prose, false);
    assert!(
        catalog.build(None).retained_plain_bytes() > 0,
        "visible event has selection geometry"
    );
}

/// Text drawn with a place in the selection, in the order drawn.
#[derive(Default)]
struct PlacedInSelection(Vec<(u64, String)>);

impl iced::advanced::widget::Operation for PlacedInSelection {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation)) {
        visit(self);
    }
    fn custom(
        &mut self,
        _: Option<&widget::Id>,
        _: iced::Rectangle,
        state: &mut dyn std::any::Any,
    ) {
        if let Some(prose) = state.downcast_ref::<selectable_prose::State>()
            && let Some(logical) = &prose.logical
        {
            self.0.push((logical.identity, prose.plain.to_string()));
        }
    }
}

/// A delivered message's heading goes on beneath its row where it has more
/// lines, or a first line longer than the row carries. Each is selected in
/// its place above the message.
#[test]
fn an_opened_deliverys_heading_is_selected_as_drawn() {
    let long = "long ".repeat(300);
    let long = long.trim_end();
    for (kind, summary, heading) in [
        (
            chat::DeliveryKind::Message,
            "Suite passes\nTwo were slow\nOne was skipped".to_owned(),
            vec!["Two were slow\nOne was skipped".to_owned()],
        ),
        (
            chat::DeliveryKind::Message,
            format!("{long}\nlater"),
            vec!["later".to_owned(), format!("Message from tester: {long}")],
        ),
        (
            chat::DeliveryKind::Notice,
            long.to_owned(),
            vec![long.to_owned()],
        ),
        (
            chat::DeliveryKind::Message,
            "Suite passes".to_owned(),
            vec![],
        ),
    ] {
        let mut item = frame_cost::transcript(1).remove(0);
        item.id = "delivery".into();
        item.content = ItemContent::Delivery {
            kind,
            from: "tester".into(),
            sender: "tester-session".into(),
            summary,
            body: "All the details.".into(),
        };
        let (mut runtime, _handle) = frame_cost::live_runtime(&[item]);
        let item = runtime.snapshot.items[0].clone();
        let selected = |runtime: &Runtime| {
            let mut catalog = selection::Source::default();
            runtime.selection_item(&mut catalog, &item, turn::Slot::Prose, true);
            catalog
                .build(None)
                .search_blocks()
                .into_iter()
                .map(|(identity, text)| (identity, text.to_string()))
                .collect::<Vec<_>>()
        };
        assert!(selected(&runtime).is_empty(), "closed, it shows none of it");
        runtime.expanded.edit().insert(item.id.clone());
        let selected = selected(&runtime);
        let mut expected = heading;
        expected.push("All the details.".into());
        assert_eq!(
            selected.iter().map(|(_, text)| text).collect::<Vec<_>>(),
            expected.iter().collect::<Vec<_>>()
        );
        let settings = design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT);
        let renderer = crate::app::tests::headless_renderer();
        let mut view = runtime.delivery_view(&item, &runtime.cache[&item.id], settings);
        let (mut tree, node) = laid_out(&mut view, &renderer, iced::Size::new(600.0, 4000.0));
        let drawn = operated(
            &mut view,
            &mut tree,
            &node,
            &renderer,
            PlacedInSelection::default(),
        );
        assert_eq!(drawn.0, selected);
    }
}

/// An open launch is selected as its detail draws it: a brief its agents
/// share above their prompts, then what came back, but for the reason a
/// refused launch gives, which its row says.
#[test]
fn an_open_launch_is_selected_as_drawn() {
    use chat::ToolStatus::{Failed, Succeeded};
    let audit = r#"{"description":"Audit","prompt":"Audit it."}"#;
    let shared = r#"{"context":"Shared notes","tasks":[{"name":"Docs","agent":"task","task":"Write docs"},{"name":"Tests","agent":"task","task":"Write tests"}]}"#;
    let refusal = "Agent type 'reviewer' not found";
    for (provider, name, input, output, status, expected) in [
        (
            Provider::Claude,
            "Agent",
            audit,
            refusal,
            Failed,
            vec!["Audit it."],
        ),
        (
            Provider::Claude,
            "Agent",
            audit,
            "All clear.",
            Succeeded,
            vec!["Audit it.", "All clear."],
        ),
        (
            Provider::Omp,
            "task",
            shared,
            "",
            Succeeded,
            vec!["Shared notes", "Write docs", "Write tests"],
        ),
    ] {
        let item = chat::Item {
            id: "launch".into(),
            role: chat::Role::Assistant,
            content: ItemContent::Tool {
                name: name.into(),
                input: input.into(),
                output: output.into(),
                status,
            },
            started_at: None,
            at: None,
        };
        let (mut runtime, _handle) =
            frame_cost::live_runtime_of(provider, std::slice::from_ref(&item));
        runtime.expanded.edit().insert(item.id.clone());
        let mut catalog = selection::Source::default();
        runtime.selection_item(&mut catalog, &item, turn::Slot::Card, true);
        let selected: Vec<_> = catalog
            .build(None)
            .search_blocks()
            .into_iter()
            .map(|(identity, text)| (identity, text.to_string()))
            .collect();
        assert_eq!(
            selected.iter().map(|(_, text)| text).collect::<Vec<_>>(),
            expected
        );
        let settings = design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT);
        let renderer = crate::app::tests::headless_renderer();
        let cached = &runtime.cache[&item.id];
        let coordinated = cached.coordination.as_deref().expect("a launch");
        let mut card = runtime.coordination_card(&item, cached, coordinated, settings);
        let (mut tree, node) = laid_out(&mut card, &renderer, iced::Size::new(600.0, 4000.0));
        let drawn = operated(
            &mut card,
            &mut tree,
            &node,
            &renderer,
            PlacedInSelection::default(),
        );
        assert_eq!(drawn.0, selected);
    }
}

/// A command that only waited for an agent draws the messages that arrived
/// above its output, and leaves the agent's answer to the output.
#[test]
fn a_lone_waits_result_is_selected_in_its_output() {
    let item = chat::Item {
        id: "wait".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Command {
            label: String::new(),
            command: "cagents agent wait 1a2b3c4d".into(),
            working_directory: "/project".into(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: None,
            output: "agent 1a2b3c4d (codex) run 5e6f7a8b Succeeded\n\nAll green.\n\n\n\
                     Messages arrived while waiting:\n\nab12  from the user\n  hi\n\n\
                     hint: `cagents reply ab12 MESSAGE` answers it; \
                     `cagents agent wait 1a2b3c4d` waits again"
                .into(),
        },
        started_at: None,
        at: None,
    };
    let (mut runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
    runtime.expanded.edit().insert(item.id.clone());
    let coordinated = runtime.cache[&item.id].coordination.as_deref().unwrap();
    assert!(!coordinated.is_card());
    assert_eq!(coordinated.contents().count(), 2);
    let mut catalog = selection::Source::default();
    runtime.selection_item(&mut catalog, &item, turn::Slot::Card, true);
    let blocks = catalog.build(None).search_blocks();
    let holds = |said: &str| blocks.iter().any(|(_, text)| text.as_ref() == said);
    assert!(holds("hi"));
    assert!(!holds("All green."));
}

#[test]
fn queued_and_notice_widgets_copy_through_logical_catalog() {
    use iced::advanced::{layout, widget::Tree};
    let items = frame_cost::transcript(1);
    let mut delivery = items[0].clone();
    delivery.id = "delivery-notice".into();
    delivery.content = ItemContent::Delivery {
        kind: chat::DeliveryKind::Notice,
        from: String::new(),
        sender: "notice-task".into(),
        summary: "Provider report".into(),
        body: "Delivered warning".into(),
    };
    let mut sources = items.clone();
    sources.push(delivery);
    let (mut runtime, _handle) = frame_cost::live_runtime(&sources);
    let delivery = runtime.snapshot.items.last().unwrap().clone();
    runtime.expanded.edit().insert(delivery.id.clone());
    let queued = Queued {
        automatic_account: false,
        prompt: prompt::LocalPrompt::new("Queued message".into(), vec![]),
        resolved_text: "Queued message".into(),
        model: None,
        expected_permission: None,
        device_draft_recipe: None,
        unnamed_arguments: None,
        draft: runtime.session.clone(),
        shared_source: None,
        chosen: (None, None),
        since: None,
        rechecking: false,
        admission: None,
    };
    let source = queued.prompt.source.clone();
    runtime.queued = Some(queued);
    let (run, ready) = preparation::local_reply_for_test(&mut runtime);
    let prepared = runtime
        .preparation
        .accept_local(runtime.target, run, &source, ready)
        .unwrap();
    prepared.install_local(&mut runtime.queued.as_mut().unwrap().prompt.presentation);
    let queued = runtime.queued.as_ref().unwrap();
    let cached = &runtime.cache[&delivery.id];
    let settings = design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT);
    let first = notice_identity(Some("turn-a"), "Repeated failure");
    let second = notice_identity(Some("turn-b"), "Repeated failure");
    assert_ne!(first, second);
    let mut builder = selection::Catalog::builder();
    builder.logical(first, Arc::from("Repeated failure"));
    builder.plain("queued-prompt", &[2], Arc::from("Queued message"));
    builder.plain(&delivery.id, &[2], Arc::from("Delivered warning"));
    builder.logical(second, Arc::from("Repeated failure"));
    let content = widget::column::with_children(vec![
        notice_entry("Repeated failure", runtime.target, first),
        runtime.queued_view(queued),
        runtime.delivery_view(&delivery, cached, settings),
        notice_entry("Repeated failure", runtime.target, second),
    ]);
    let mut element = selection::transcript_catalogued(
        content,
        runtime.target,
        None,
        builder.finish(),
        Default::default(),
    );
    let renderer = crate::app::tests::headless_renderer();
    let mut tree = Tree::new(&element);
    let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, 1200.0));
    let mut node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let text = operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        PlacedProse::default(),
    );
    assert_eq!(
        text.0
            .iter()
            .map(|(text, _)| text.clone())
            .collect::<Vec<_>>(),
        [
            "Repeated failure",
            "Queued message",
            "Delivered warning",
            "Repeated failure"
        ]
    );
    let first = text.0.first().unwrap().1;
    let last = text.0.last().unwrap().1;
    let start = iced::Point::new(first.x, first.y + 3.0);
    let end = iced::Point::new(last.x + last.width + 5.0, last.y + last.height + 1.0);
    let copied = drag_copy(
        &mut element,
        &mut tree,
        &mut node,
        &renderer,
        &limits,
        (start, end),
    );
    assert_eq!(
        copied,
        "Repeated failure\n\nQueued message\n\nDelivered warning\n\nRepeated failure"
    );
}

#[test]
fn pointer_copy_across_visual_paragraph_and_code_chunks_adds_no_separators() {
    use iced::advanced::{
        layout,
        widget::{Operation, Tree},
    };
    use iced::futures::StreamExt;
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for (source, raw_code) in [
        ("bounded αβ words ".repeat(300), false),
        ("αβ item line\n\n".repeat(300), true),
        ("αβ item line\r\n\r\n".repeat(300), true),
    ] {
        let item = chat::Item {
            id: "copy-source".into(),
            role: chat::Role::Assistant,
            content: ItemContent::Text {
                text: source.clone(),
                thinking: false,
                phase: chat::Phase::Final,
            },
            at: None,
            started_at: None,
        };
        let (runtime, _handle) = frame_cost::live_runtime(&[item]);
        let target = runtime.target;
        let cached = &runtime.cache["copy-source"];
        let mut builder = selection::Catalog::builder();
        let item = cached.item.as_ref().unwrap().id.clone();
        if raw_code {
            // Code copy retains the raw CRLF and terminal newline rather
            // than testing only a Markdown parser's normalized projection.
            builder.plain(&item, &[0], Arc::from(source.as_str()));
        } else {
            builder.markdown(&item, &[0], cached.markdown.items());
        }
        let catalog = builder.finish();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.cards
            .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
        let expected = catalog
            .search_blocks()
            .into_iter()
            .map(|(_, text)| text.to_string())
            .collect::<String>();
        let code_source: Arc<str> = Arc::from(source.as_str());
        let reader_source = super::super::reader_source::Source::new(&source);
        let make = |app: &Cagents| {
            let Some(CardRuntime::Chat(runtime)) = app.cards.get(&target.card) else {
                panic!("copy fixture retains its live runtime");
            };
            let cached = &runtime.cache["copy-source"];
            let body = if raw_code {
                let code = prose::code_text(
                    code_source.clone(),
                    None,
                    design::TEXT_BODY.into(),
                    iced::Font::MONOSPACE,
                    target,
                    None,
                    Some(selectable_prose::Logical::new(
                        selection::logical_identity(&item, &[0]),
                        0,
                    )),
                    Some(cached.flow_cache.clone()),
                    Some(reader_source.clone()),
                );
                widget::scrollable(code)
                    .direction(iced::widget::scrollable::Direction::Horizontal(
                        iced::widget::scrollable::Scrollbar::new(),
                    ))
                    .width(Length::Fill)
                    .into()
            } else {
                prose::view(
                    cached,
                    design::markdown_settings(&cosmic::Theme::dark(), design::TEXT_TRANSCRIPT),
                    target,
                    None,
                )
            };
            let content = scroll::transcript(body, target, None, vec![], true, vec![]);
            selection::transcript_catalogued(
                content,
                target,
                None,
                catalog.clone(),
                Default::default(),
            )
        };
        let mut element = make(&app);
        let renderer = crate::app::tests::headless_renderer();
        let mut tree = Tree::new(&element);
        let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, 30000.0));
        let mut node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        // Follow actual Redraw -> FlowRequest -> admitted worker ->
        // FlowReady -> owner revision -> retained diff/layout. Completing
        // an Entry directly cannot invalidate a retained paragraph node.
        let viewport = iced::Rectangle::with_size(iced::Size::new(600.0, 30000.0));
        let mut settled = false;
        for _ in 0..64 {
            let mut messages = Vec::new();
            let mut shell = iced::advanced::Shell::new(&mut messages);
            element.as_widget_mut().update(
                &mut tree,
                &iced::Event::Window(iced::window::Event::RedrawRequested(
                    iced::time::Instant::now(),
                )),
                iced::advanced::Layout::new(&node),
                iced::mouse::Cursor::Unavailable,
                &renderer,
                &mut iced::advanced::clipboard::Null,
                &mut shell,
                &viewport,
            );
            let invalid = shell.is_layout_invalid();
            let mut shaped = false;
            drop(element);
            for message in messages {
                let is_request = matches!(&message, Message::ChatUi(Action::FlowRequest(..)));
                let task = app.update(message);
                if !is_request {
                    drop(task);
                    continue;
                }
                shaped = true;
                let ready = executor.block_on(async {
                    tokio::time::timeout(Duration::from_secs(10), async {
                        let mut task = task;
                        let mut available = Box::pin(flow_layout::availability_stream());
                        for _ in 0..64 {
                            if let Some(mut stream) = iced::runtime::task::into_stream(task) {
                                while let Some(effect) = stream.next().await {
                                    if let iced::runtime::Action::Output(cosmic::Action::App(
                                        message @ Message::ChatUi(Action::FlowReady(..)),
                                    )) = effect
                                    {
                                        return message;
                                    }
                                }
                            }
                            // A denied admission waits for the same real
                            // availability notification used by the UI.
                            task = app.update(available.next().await.expect("Flow availability"));
                        }
                        panic!("actual Flow request did not complete");
                    })
                    .await
                    .expect("bounded actual Flow worker completes")
                });
                drop(app.update(ready));
            }
            element = make(&app);
            tree.diff(element.as_widget_mut());
            node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            if !invalid && !shaped {
                settled = true;
                break;
            }
        }
        assert!(settled, "actual Flow and transcript layouts converge");
        #[derive(Default)]
        struct ReadText(Vec<(String, iced::Rectangle, usize, bool)>);
        impl Operation for ReadText {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn custom(
                &mut self,
                _: Option<&iced::advanced::widget::Id>,
                bounds: iced::Rectangle,
                state: &mut dyn std::any::Any,
            ) {
                if let Some(prose) = state.downcast_mut::<selectable_prose::State>() {
                    if prose.empty_line_caret() {
                        assert_eq!(bounds.width, 0.0, "caret adds no horizontal content extent");
                        assert!(bounds.height > 0.0);
                        let logical = prose.logical.as_ref().unwrap();
                        let caret = prose
                            .logical_byte_bounds(logical.identity, logical.start)
                            .expect("empty physical row exposes its logical caret");
                        assert!(caret.width > 0.0 && caret.height > 0.0);
                    }
                    self.0.push((
                        prose.plain.to_string(),
                        bounds,
                        prose.logical.as_ref().map_or(0, |logical| logical.start),
                        prose.empty_line_caret(),
                    ));
                }
            }
        }
        let text = operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            ReadText::default(),
        );
        assert!(
            !text.0.is_empty(),
            "current selectable glyph geometry is mounted"
        );
        if raw_code {
            assert_eq!(
                expected, source,
                "raw code oracle preserves every newline byte"
            );
            assert!(
                text.0.iter().filter(|(_, _, _, caret)| *caret).count() > 1,
                "both middle and terminal empty rows are mounted"
            );
            assert!(
                text.0.len() > 2,
                "code selection crosses real physical row widgets"
            );
            let ending = if source.contains("\r\n") {
                "\r\n"
            } else {
                "\n"
            };
            for (plain, _, start, caret) in &text.0 {
                if *caret {
                    assert_eq!(
                        plain, ending,
                        "visual blank retains its exact LF/CRLF bytes"
                    );
                    assert_eq!(
                        source.get(*start..*start + plain.len()),
                        Some(plain.as_str()),
                        "blank caret belongs to its current logical source slice"
                    );
                }
            }
            let terminal = text.0.last().unwrap();
            assert!(
                terminal.3,
                "terminal physical blank has real caret geometry"
            );
            assert_eq!(
                terminal.2 + terminal.0.len(),
                source.len(),
                "terminal caret covers the original source endpoint"
            );
        } else {
            assert_eq!(
                text.0.len(),
                1,
                "paragraph preserves one full-context shaped flow"
            );
            assert_eq!(text.0[0].0, expected);
        }
        let first = text.0.first().unwrap().1;
        let last = text.0.last().unwrap().1;
        let start = iced::Point::new(first.x, first.y + 3.0);
        let end = iced::Point::new(last.x + last.width + 5.0, last.y + last.height + 1.0);
        let mut selections = vec![(start, end, expected.as_str())];
        if raw_code {
            let blank = &text.0[1];
            let next = &text.0[2];
            assert!(blank.3 && !next.3);
            assert_eq!(
                next.2,
                blank.2 + blank.0.len(),
                "middle blank and next row are adjacent original source ranges"
            );
            selections.push((
                iced::Point::new(blank.1.x + 5.0, blank.1.y + blank.1.height / 2.0),
                iced::Point::new(next.1.x, next.1.y + 3.0),
                &source[blank.2..next.2],
            ));
        }
        for (start, end, expected_selection) in selections {
            let copied = drag_copy(
                &mut element,
                &mut tree,
                &mut node,
                &renderer,
                &limits,
                (start, end),
            );
            assert_eq!(
                copied, expected_selection,
                "pointer copy preserves exact logical bytes, including empty physical rows"
            );
        }
    }
}

#[test]
fn waiting_queue_is_bounded_and_independent_of_transcript_scroll() {
    let mut runtime = Runtime::draft(
        Target {
            card: CardId::new(),
            generation: 0,
        },
        chat::Session {
            id: crate::model::TerminalId::new(),
            launch: chat::Launch {
                provider: Provider::Claude,
                recipe: crate::model::LaunchRecipe::shell(PathBuf::from("/unused")).unwrap(),
                session_id: None,
                draft_model: None,
            },
            proof: None,
            terminal: None,
            owned_codex_listener: None,
            native_continuity: chat::NativeContinuity::ReconnectOnly,
        },
        Snapshot::default(),
        true,
        crate::settings::SyntaxTheme::default(),
    );
    assert!(runtime.queue_view(false, true, 900.0).is_none());
    runtime.followups.push(super::super::Followup::new(
        0,
        "Local follow-up".into(),
        Vec::new(),
        None,
    ));
    assert!(runtime.queue_view(false, true, 900.0).is_some());
    runtime.selected_subagent = Some("child".into());
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.capabilities.queue_remove = true;
    snapshot.capabilities.queue_start = true;
    snapshot.queued_messages = (0..chat::QueuedMessage::LIMIT)
        .map(|id| chat::QueuedMessage::new(id.to_string(), "Long queued prompt\n".repeat(100)))
        .collect();
    let renderer = crate::app::tests::headless_renderer();
    for width in [320.0, 400.0, 960.0] {
        let mut element = runtime.queue_view(false, true, width).unwrap();
        let mut tree = iced::advanced::widget::Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &iced::advanced::layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, 1000.0)),
        );
        assert_eq!(node.size().width, width);
        assert!(
            node.size().height < 240.0,
            "queue must leave room for transcript and composer: {:?}",
            node.size()
        );
    }
}

#[test]
fn reasoning_finishes_on_any_later_item_in_its_own_stream() {
    let thought = Arc::new(chat::Item {
        id: "thought".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Text {
            text: "A thought".into(),
            thinking: true,
            phase: chat::Phase::Commentary,
        },
        at: None,
        started_at: None,
    });
    assert!(!reasoning_finished(std::slice::from_ref(&thought), true, 0));
    assert!(reasoning_finished(std::slice::from_ref(&thought), false, 0));
    let successors = [
        thought.content.clone(),
        ItemContent::Text {
            text: "Progress".into(),
            thinking: false,
            phase: chat::Phase::Commentary,
        },
        ItemContent::Text {
            text: "Answer".into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
        ItemContent::Command {
            label: "probe".into(),
            command: "echo probe".into(),
            working_directory: String::new(),
            action: chat::CommandAction::Run,
            output: String::new(),
            status: chat::ToolStatus::Running,
            exit_code: None,
            duration_ms: None,
        },
        ItemContent::Tool {
            name: "Read".into(),
            input: "{}".into(),
            output: String::new(),
            status: chat::ToolStatus::Running,
        },
    ];
    for content in successors {
        let next = Arc::new(chat::Item {
            id: "next".into(),
            content,
            ..(*thought).clone()
        });
        let items = vec![thought.clone(), next];
        assert!(reasoning_finished(&items, true, 0));
        assert!(!reasoning_finished(&items, true, 1));
    }
    let user = Arc::new(chat::Item {
        id: "user".into(),
        role: chat::Role::User,
        ..(*thought).clone()
    });
    assert!(reasoning_finished(&[thought.clone(), user], true, 0));
    let child = chat::Subagent {
        items: vec![thought.clone()],
        status: chat::ToolStatus::Running,
        ..native_child_fixture()
    };
    let parent = vec![
        thought.clone(),
        Arc::new(chat::Item {
            id: "parent-command".into(),
            ..(*thought).clone()
        }),
    ];
    assert!(reasoning_finished(&parent, true, 0));
    assert!(!reasoning_finished(&child.items, child.status.is_live(), 0));
    let mut child = child;
    child.items.push(Arc::new(chat::Item {
        id: "child-command".into(),
        content: ItemContent::Tool {
            name: "Read".into(),
            input: "{}".into(),
            output: String::new(),
            status: chat::ToolStatus::Running,
        },
        ..(*thought).clone()
    }));
    assert!(reasoning_finished(&child.items, child.status.is_live(), 0));
}

#[test]
fn finished_reasoning_uses_its_own_end_before_successor_or_turn_timing() {
    let mut thought = chat::Item {
        id: "timed-thought".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Text {
            text: String::new(),
            thinking: true,
            phase: chat::Phase::Commentary,
        },
        started_at: Some(1_000),
        at: Some(13_000),
    };
    let later = Arc::new(chat::Item {
        id: "delayed-tool".into(),
        started_at: Some(90_000),
        at: Some(100_000),
        ..thought.clone()
    });
    for text in ["", "[Redacted thinking]", "A readable thought"] {
        if let ItemContent::Text { text: body, .. } = &mut thought.content {
            *body = text.into();
        }
        for items in [
            vec![Arc::new(thought.clone())],
            vec![Arc::new(thought.clone()), later.clone()],
        ] {
            assert_eq!(
                reasoning_elapsed(&items, 0, true, Some(200_000)).as_deref(),
                Some("12s")
            );
            assert_eq!(reasoning_elapsed(&items, 0, false, Some(200_000)), None);
        }
    }
    thought.at = thought.started_at;
    assert_eq!(
        reasoning_elapsed(&[Arc::new(thought.clone())], 0, true, None),
        None,
        "under a second has no duration to show"
    );
    thought.at = None;
    let items = vec![Arc::new(thought.clone()), later];
    assert_eq!(
        reasoning_elapsed(&items, 0, true, None).as_deref(),
        Some("1m 29s")
    );
    let items = vec![Arc::new(thought.clone())];
    assert_eq!(
        reasoning_elapsed(&items, 0, true, Some(66_000)).as_deref(),
        Some("1m 5s")
    );
    assert_eq!(reasoning_elapsed(&items, 0, true, None), None);
    thought.started_at = None;
    thought.at = Some(13_000);
    assert_eq!(
        reasoning_elapsed(&[Arc::new(thought.clone())], 0, true, None),
        None,
        "a last-update timestamp alone does not establish a zero-length interval"
    );
}

/// A thought's end is read from its own position in the stream, so a
/// thought in the middle of a turn ends where the next item starts, and only
/// the last item can still be thinking.
#[test]
fn reasoning_reads_its_end_from_its_own_position() {
    let item = |id: &str, started_at, at| {
        Arc::new(chat::Item {
            id: id.into(),
            role: chat::Role::Assistant,
            content: ItemContent::Text {
                text: "Weighing the options".into(),
                thinking: true,
                phase: chat::Phase::Commentary,
            },
            started_at: Some(started_at),
            at,
        })
    };
    let items = [
        item("first", 1_000, Some(2_000)),
        item("second", 2_000, Some(3_000)),
        item("middle", 10_000, None),
        item("last", 25_000, None),
    ];
    assert!(reasoning_finished(&items, true, 2));
    assert!(!reasoning_finished(&items, true, 3));
    assert_eq!(
        reasoning_elapsed(&items, 2, true, Some(90_000)).as_deref(),
        Some("15s"),
        "the next item's start ends the middle thought, not the turn's end"
    );
    assert_eq!(
        reasoning_elapsed(&items, 3, true, Some(90_000)).as_deref(),
        Some("1m 5s"),
        "only the last item ends with the turn"
    );
    assert_eq!(reasoning_elapsed(&items, 4, true, Some(90_000)), None);
}

/// A sent message is drawn again when one of its chips opens another quote.
#[test]
fn an_opened_quote_redraws_its_message() {
    let quote =
        |file| format!("About {file}:3, in the staged changes:\n\n```rs\nlet a = 1;\n```\n\n");
    let asked = format!("{}{}Why two?", quote("src/a.rs"), quote("src/b.rs"));
    let sent = message("sent", chat::Role::User, &asked, false, 1_000);
    let (mut runtime, _handle) = prepared_runtime_for_test(&[sent]);
    let item = runtime.snapshot.items[0].clone();
    let mut drawn = vec![fingerprints(&runtime, true)];
    for index in 0..2 {
        let key = runtime.fold_key(&item, &crate::app::chat_ui::prompt::quote_part(index));
        runtime.unfolded.edit().clear();
        runtime.unfolded.edit().insert(key);
        assert_eq!(runtime.open_quote(&item), Some(index));
        let now = fingerprints(&runtime, true);
        assert!(!drawn.contains(&now), "quote {index}");
        drawn.push(now);
    }
}

/// The mark of a match in a question is drawn, and goes with the search.
#[test]
fn a_match_in_a_quoted_question_redraws_its_message() {
    let asked = "About src/a.rs:3, in the staged changes:\n\n```rs\nlet a = 1;\n```\n\nWhy one?";
    let sent = message("sent", chat::Role::User, asked, false, 1_000);
    let (runtime, _handle) = prepared_runtime_for_test(&[sent]);
    let target = runtime.target;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    let mut drawn = Vec::new();
    for query in ["", "why", "one", "let a"] {
        drop(find_navigation::find_for_test(
            &mut app,
            target,
            query.into(),
        ));
        let runtime = app.chat_runtime_mut(target).unwrap();
        let now = fingerprints(runtime, true);
        assert!(!drawn.contains(&now), "{query}");
        drawn.push(now);
    }
}

/// The lines of an opened quote are selected like the text around them, and
/// copy as just the lines. What Copy message gives is the text as it was sent.
#[test]
fn an_opened_quote_is_part_of_what_a_selection_copies() {
    let question = format!("{}Why both?", "One line of a long question.\n".repeat(20));
    let long = " let c = 3;\n".repeat(400);
    for code in ["+let a = 1;\n-let b = 2;", long.trim_end()] {
        let asked = format!(
            "About src/a.rs:3-4, in the staged changes:\n\n```diff\n{code}\n```\n\n{question}"
        );
        let sent = message("sent", chat::Role::User, &asked, false, 1_000);
        let answer = message("answer", chat::Role::Assistant, "Because.", false, 2_000);
        let (mut runtime, _handle) = prepared_runtime_for_test(&[sent, answer]);
        let item = runtime.snapshot.items[0].clone();
        let copied = |runtime: &Runtime| {
            let (catalog, _) = runtime.selection_document();
            let (start, end) = catalog.endpoints().unwrap();
            catalog.copy(start, end).unwrap()
        };
        let short = prompt::preview(&question).0;
        assert_eq!(copied(&runtime), format!("{short}\n\nBecause."));

        runtime.toggle_quote(&item, 0);
        assert_eq!(copied(&runtime), format!("{code}\n\n{short}\n\nBecause."));
        runtime.expanded.edit().insert("sent".into());
        assert_eq!(
            copied(&runtime),
            format!("{code}\n\n{question}\n\nBecause.")
        );
        let (catalog, _) = runtime.selection_document();
        let quoted = selection::logical_identity("sent", &prompt::quote_path(0));
        assert_eq!(catalog.text(quoted).as_deref(), Some(code));
        assert_eq!(item.logical_copy_body(), Some(asked.as_str()));

        runtime.toggle_quote(&item, 0);
        assert_eq!(copied(&runtime), format!("{question}\n\nBecause."));
    }
}

#[test]
fn reasoning_own_end_changes_invalidate_parent_and_mounted_child_rows() {
    use iced::advanced::{Layout, layout, widget::Tree};
    let thought = chat::Item {
        id: "metadata-thought".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Text {
            text: "Recorded thought".into(),
            thinking: true,
            phase: chat::Phase::Commentary,
        },
        started_at: Some(1_000),
        at: Some(13_000),
    };
    let (mut runtime, handle) = frame_cost::live_runtime(std::slice::from_ref(&thought));
    let before = fingerprints(&runtime, true);
    let content_revision = runtime.cache[&thought.id].revision;
    Arc::make_mut(&mut Arc::make_mut(&mut runtime.snapshot).items[0]).at = Some(25_000);
    assert_eq!(runtime.cache[&thought.id].revision, content_revision);
    assert_ne!(
        before,
        fingerprints(&runtime, true),
        "own-end metadata changes the retained parent row"
    );
    Arc::make_mut(&mut runtime.snapshot)
        .subagents
        .push(chat::Subagent {
            items: vec![Arc::new(thought.clone())],
            status: chat::ToolStatus::Succeeded,
            ..native_child_fixture()
        });
    runtime.selected_subagent = Some("native-child".into());
    let mut published = (*runtime.snapshot).clone();
    published.generation += 1;
    handle.publish_delta_snapshot_for_test(published);
    runtime.refresh();
    let snapshot = runtime.snapshot.clone();
    runtime.prepare_child_cache(&snapshot);
    preparation::drain_fixture(&mut runtime);
    assert!(runtime.child_cache.contains_key(&thought.id));
    let renderer = crate::app::tests::headless_renderer();
    let mut tree = Tree::empty();
    let render = |runtime: &Runtime, tree: &mut Tree| {
        let mut element = view_at(runtime, 600.0);
        tree.diff(&mut element);
        let node = element.as_widget_mut().layout(
            tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, 900.0)),
        );
        let accessible = element.as_widget().a11y_nodes(
            Layout::new(&node),
            tree,
            iced::mouse::Cursor::Unavailable,
        );
        a11y_nodes(&accessible)
            .filter_map(|node| node.node().label().map(str::to_owned))
            .collect::<Vec<_>>()
    };
    let before = render(&runtime, &mut tree);
    assert!(
        before
            .iter()
            .any(|name| name == "Reasoning: Recorded thought · 12s"),
        "{before:?}"
    );
    let revision = runtime.child_cache[&thought.id].revision;
    Arc::make_mut(&mut Arc::make_mut(&mut runtime.snapshot).subagents[0].items[0]).at =
        Some(25_000);
    assert_eq!(runtime.child_cache[&thought.id].revision, revision);
    let after = render(&runtime, &mut tree);
    assert!(
        after
            .iter()
            .any(|name| name == "Reasoning: Recorded thought · 24s"),
        "{after:?}"
    );
    assert!(
        !after
            .iter()
            .any(|name| name == "Reasoning: Recorded thought · 12s")
    );
}

#[test]
fn reasoning_rows_use_the_selected_subagents_completion_and_duration() {
    use iced::advanced::Layout;
    use iced_accessibility::accesskit::Role;
    let thought = chat::Item {
        id: "shared-thought".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Text {
            text: "**First thought**\nLatest line".into(),
            thinking: true,
            phase: chat::Phase::Commentary,
        },
        started_at: Some(1_000),
        at: Some(13_000),
    };
    let next = chat::Item {
        id: "command".into(),
        content: ItemContent::Tool {
            name: "Read".into(),
            input: "{}".into(),
            output: String::new(),
            status: chat::ToolStatus::Running,
        },
        started_at: Some(25_000),
        at: Some(25_000),
        ..thought.clone()
    };
    let (mut runtime, _handle) = frame_cost::live_runtime(&[thought.clone(), next.clone()]);
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.busy = true;
    snapshot.subagents.push(chat::Subagent {
        items: vec![Arc::new(thought.clone())],
        status: chat::ToolStatus::Running,
        ..native_child_fixture()
    });
    runtime.selected_subagent = Some("native-child".into());
    let renderer = crate::app::tests::headless_renderer();
    let label = |runtime: &Runtime| {
        let mut element = runtime.text_view(
            0,
            &thought,
            &runtime.cache["shared-thought"],
            turn::Slot::Thinking,
            design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT),
        );
        let (tree, node) = laid_out(&mut element, &renderer, iced::Size::new(320.0, 800.0));
        let accessible = element.as_widget().a11y_nodes(
            Layout::new(&node),
            &tree,
            iced::mouse::Cursor::Unavailable,
        );
        a11y_nodes(&accessible)
            .find(|node| node.node().role() == Role::Button)
            .unwrap()
            .node()
            .label()
            .unwrap()
            .to_owned()
    };
    assert_eq!(
        label(&runtime),
        "Reasoning: Latest line · working",
        "parent activity cannot finish a child thought"
    );
    Arc::make_mut(&mut runtime.snapshot).subagents[0]
        .items
        .push(Arc::new(next));
    assert_eq!(
        label(&runtime),
        "Reasoning: First thought · 12s",
        "a child's tool call finishes its previous thought while the child runs"
    );
    let child = &mut Arc::make_mut(&mut runtime.snapshot).subagents[0];
    child.items.pop();
    child.status = chat::ToolStatus::Succeeded;
    assert_eq!(
        label(&runtime),
        "Reasoning: First thought · 12s",
        "parent busy state cannot revive a completed child"
    );
}

#[test]
fn historical_reasoning_pages_do_not_show_live_status_or_borrow_the_latest_turns_end() {
    use iced::advanced::Layout;
    let renderer = crate::app::tests::headless_renderer();
    for body in ["**Earlier thought**\nLater line", ""] {
        let thought = chat::Item {
            id: "historical-thought".into(),
            role: chat::Role::Assistant,
            content: ItemContent::Text {
                text: body.into(),
                thinking: true,
                phase: chat::Phase::Commentary,
            },
            started_at: Some(1_000),
            at: Some(13_000),
        };
        let (mut runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&thought));
        let snapshot = Arc::make_mut(&mut runtime.snapshot);
        snapshot.has_later = true;
        snapshot.finished_at = Some(99_000);
        for busy in [true, false] {
            Arc::make_mut(&mut runtime.snapshot).busy = busy;
            let mut element = runtime.text_view(
                0,
                &thought,
                &runtime.cache[&thought.id],
                turn::Slot::Thinking,
                design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT),
            );
            let (tree, node) = laid_out(&mut element, &renderer, iced::Size::new(320.0, 800.0));
            let accessible = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                iced::mouse::Cursor::Unavailable,
            );
            let labels = a11y_nodes(&accessible)
                .filter_map(|node| node.node().label())
                .collect::<Vec<_>>();
            let expected = if body.is_empty() {
                "Thought for 12s"
            } else {
                "Reasoning: Earlier thought · 12s"
            };
            assert!(labels.contains(&expected), "older page labels: {labels:?}");
            assert!(
                !labels
                    .iter()
                    .any(|label| label.contains("Thinking") || label.contains("38s"))
            );
        }
        let before = fingerprints(&runtime, true);
        Arc::make_mut(&mut runtime.snapshot).finished_at = Some(123_000);
        assert_eq!(
            before,
            fingerprints(&runtime, true),
            "latest turn timing cannot invalidate historical reasoning"
        );
    }
}

/// A closed reasoning row names the thought by its first line; an open one
/// shows the text once, beneath a header naming it by its time.
#[test]
fn an_open_reasoning_row_shows_its_text_once() {
    let thought = chat::Item {
        id: "summary-thought".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Text {
            text: "**Checking the cache**\n\nThe key changed with the toolchain.".into(),
            thinking: true,
            phase: chat::Phase::Final,
        },
        started_at: Some(1_000),
        at: Some(13_000),
    };
    let (mut runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&thought));
    // The row is the transcript's own item, which a disclosure names.
    let thought = runtime.snapshot.items[0].clone();
    let renderer = crate::app::tests::headless_renderer();
    let texts = |runtime: &Runtime| {
        let mut element = runtime.text_view(
            0,
            &thought,
            &runtime.cache[&thought.id],
            turn::Slot::Thinking,
            design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT),
        );
        let (mut tree, node) = laid_out(&mut element, &renderer, iced::Size::new(600.0, 800.0));
        let texts = operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            TextsAndProse::default(),
        );
        texts.0
    };
    let title = |texts: &[String]| {
        texts
            .iter()
            .filter(|text| text.contains("Checking the cache"))
            .count()
    };
    let closed = texts(&runtime);
    assert_eq!(title(&closed), 1, "{closed:?}");
    assert!(!closed.iter().any(|text| text.contains("toolchain")));
    let row = runtime.row_target(&thought);
    runtime.row_expansions.edit().push((row, true));
    let open = texts(&runtime);
    assert_eq!(title(&open), 1, "the open row repeats its title: {open:?}");
    assert!(
        open.iter().any(|text| text == "Thought for 12s"),
        "{open:?}"
    );
    assert!(
        open.iter().any(|text| text.contains("toolchain")),
        "{open:?}"
    );
}

#[test]
fn reasoning_preview_rows_keep_duration_disclosure_and_full_width_at_narrow_sizes() {
    use iced::advanced::Layout;
    use iced_accessibility::accesskit::Role;
    let thought = chat::Item {
        id: "thought".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Text {
            text: "**First thought**\nLatest line".into(),
            thinking: true,
            phase: chat::Phase::Commentary,
        },
        started_at: Some(1_000),
        at: Some(13_000),
    };
    let next = chat::Item {
        id: "command".into(),
        started_at: Some(25_000),
        at: Some(25_000),
        content: ItemContent::Tool {
            name: "Read".into(),
            input: "{}".into(),
            output: String::new(),
            status: chat::ToolStatus::Running,
        },
        ..thought.clone()
    };
    let renderer = crate::app::tests::headless_renderer();
    for source in ["**First thought**\nLatest line", "", "[Redacted thinking]"] {
        let mut thought = thought.clone();
        if let ItemContent::Text { text, .. } = &mut thought.content {
            *text = source.into();
        }
        let (mut runtime, _handle) = frame_cost::live_runtime(&[thought.clone(), next.clone()]);
        Arc::make_mut(&mut runtime.snapshot).busy = true;
        if source.is_empty() {
            // A terminal thought may have no successor. Its recorded turn
            // finish is still a real duration, including after cancellation.
            let snapshot = Arc::make_mut(&mut runtime.snapshot);
            snapshot.items.pop();
            snapshot.busy = false;
            snapshot.finished_at = Some(13_000);
        }
        for width in [200.0, 320.0, 960.0] {
            let mut element = runtime.text_view(
                0,
                &thought,
                &runtime.cache["thought"],
                turn::Slot::Thinking,
                design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT),
            );
            let (tree, node) = laid_out(&mut element, &renderer, iced::Size::new(width, 800.0));
            assert_eq!(node.size().width, width);
            assert!(
                node.size().height < 40.0,
                "collapsed reasoning is a single compact row"
            );
            let accessible = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                iced::mouse::Cursor::Unavailable,
            );
            let buttons = a11y_nodes(&accessible)
                .filter(|node| node.node().role() == Role::Button)
                .collect::<Vec<_>>();
            if source.starts_with("**") {
                assert_eq!(buttons.len(), 1);
                assert_eq!(
                    buttons[0].node().label(),
                    Some("Reasoning: First thought · 12s")
                );
            } else {
                assert!(
                    buttons.is_empty(),
                    "empty/redacted reasoning has nothing to expand"
                );
                let labels = a11y_nodes(&accessible)
                    .filter_map(|node| node.node().label())
                    .collect::<Vec<_>>();
                assert!(
                    labels.contains(&"Thought for 12s"),
                    "empty/redacted finished reasoning reads as one phrase: {labels:?}"
                );
                assert!(
                    !labels.contains(&"12s"),
                    "its duration is not repeated apart from it: {labels:?}"
                );
            }
        }
    }
    let (mut runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&thought));
    Arc::make_mut(&mut runtime.snapshot).busy = true;
    let mut element = runtime.text_view(
        0,
        &thought,
        &runtime.cache["thought"],
        turn::Slot::Thinking,
        design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT),
    );
    let (tree, node) = laid_out(&mut element, &renderer, iced::Size::new(320.0, 800.0));
    let accessible =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, iced::mouse::Cursor::Unavailable);
    assert!(
        a11y_nodes(&accessible).any(|node| node.node().role() == Role::Button
            && node.node().label() == Some("Reasoning: Latest line · working"))
    );
}

#[test]
fn activity_does_not_describe_prompts_completed_commands_or_older_pages_as_live_work() {
    let mut snapshot = Snapshot {
        busy: true,
        ..Snapshot::default()
    };
    snapshot.items.push(Arc::new(chat::Item {
        id: "user".into(),
        role: chat::Role::User,
        content: ItemContent::Text {
            text: "Prompt".into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
        started_at: None,
        at: None,
    }));
    assert_eq!(activity_label(&snapshot), "Working");
    Arc::make_mut(&mut snapshot.items[0]).role = chat::Role::Assistant;
    assert_eq!(activity_label(&snapshot), "Responding");
    Arc::make_mut(&mut snapshot.items[0]).content = ItemContent::Command {
        label: "Echo".into(),
        command: "echo hi".into(),
        working_directory: String::new(),
        action: chat::CommandAction::Run,
        status: chat::ToolStatus::Succeeded,
        output: "hi".into(),
        exit_code: Some(0),
        duration_ms: None,
    };
    assert_eq!(activity_label(&snapshot), "Working");
    snapshot.has_later = true;
    assert_eq!(activity_label(&snapshot), "Working");
}

#[test]
fn concrete_activity_is_inferred_from_streamed_items() {
    let mut snapshot = Snapshot {
        busy: true,
        detail: "Working".into(),
        ..Snapshot::default()
    };
    snapshot.items.push(
        chat::Item {
            id: "thought".into(),
            role: chat::Role::Assistant,
            started_at: None,
            at: None,
            content: ItemContent::Text {
                text: "Planning".into(),
                thinking: true,
                phase: chat::Phase::Commentary,
            },
        }
        .into(),
    );
    assert_eq!(activity_label(&snapshot), "Thinking");
    if let ItemContent::Text { thinking, .. } = &mut Arc::make_mut(&mut snapshot.items[0]).content {
        *thinking = false;
    }
    assert_eq!(activity_label(&snapshot), "Responding");
}

#[test]
fn following_an_unloaded_child_invalidates_its_coordination_projection() {
    use std::hash::Hasher;

    let (runtime, _) = prepared_runtime_for_test(&[]);
    let mut child = native_child_fixture();
    child.status = chat::ToolStatus::Running;
    child.detail = chat::UNLOADED_CHILD_RUNNING.into();
    child.items.clear();
    let fingerprint = |child: &chat::Subagent| {
        let mut hash = crate::fingerprint::hasher();
        runtime.hash_agent_state(child, &mut hash);
        hash.finish()
    };
    let before = fingerprint(&child);
    child.detail.clear();
    assert_ne!(before, fingerprint(&child));
}

/// The fingerprint of every exchange on screen, oldest first.
fn fingerprints(runtime: &Runtime, dark: bool) -> Vec<u64> {
    runtime
        .turns
        .iter()
        .map(|turn| runtime.turn_fingerprint(turn, dark))
        .collect()
}

/// The rows of the exchange at `turn`, each with the value that decides
/// whether it is drawn again.
/// The rows' fingerprints at a fixed time, so that only what the test
/// changed can change them, never a second ticking over between reads.
fn row_fingerprints(runtime: &Runtime, turn: usize) -> Vec<(TurnPart, u64)> {
    runtime.turn_row_fingerprints(&runtime.turns[turn], true)
}

fn message(id: &str, role: chat::Role, text: &str, thinking: bool, at: u64) -> chat::Item {
    chat::Item {
        id: id.into(),
        role,
        content: ItemContent::Text {
            text: text.into(),
            thinking,
            phase: if role == chat::Role::User {
                chat::Phase::Final
            } else {
                chat::Phase::Commentary
            },
        },
        started_at: Some(at),
        at: Some(at),
    }
}

/// Publishes what `change` makes of the chat, with the agent working,
/// and prepares it.
fn publish_working(
    runtime: &mut Runtime,
    handle: &ClientHandle,
    change: impl FnOnce(&mut Snapshot),
) {
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.busy = true;
    change(&mut snapshot);
    handle.publish_delta_snapshot_for_test(snapshot);
    runtime.refresh();
    preparation::drain_fixture(runtime);
}

/// A thought is finished by what follows it rather than by any change to
/// the thought itself, so its kept row is drawn again when the answer
/// arrives, while the prompt above it keeps its own.
#[test]
fn a_kept_thought_finishes_when_the_answer_after_it_arrives() {
    use iced::advanced::{layout, widget::Tree};
    let (mut runtime, handle) = frame_cost::live_runtime(&[
        message("prompt", chat::Role::User, "Why does it fail?", false, 0),
        message(
            "thought",
            chat::Role::Assistant,
            "**First thought**\n\nLatest line",
            true,
            1_000,
        ),
    ]);
    publish_working(&mut runtime, &handle, |_| {});
    let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
    let renderer = crate::app::tests::headless_renderer();
    let mut tree = Tree::new(
        runtime
            .turn_view(&runtime.turns[0], settings, true)
            .as_widget(),
    );
    let texts = |runtime: &Runtime, tree: &mut Tree| {
        let mut element = runtime.turn_view(&runtime.turns[0], settings, true);
        tree.diff(element.as_widget_mut());
        let node = element.as_widget_mut().layout(
            tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(640.0, 2000.0)),
        );
        let texts = operated(&mut element, tree, &node, &renderer, Texts::default());
        texts.0
    };
    let working = texts(&runtime, &mut tree);
    assert!(
        working.iter().any(|text| text.contains("Latest line"))
            && !working.iter().any(|text| text.contains("First thought")),
        "{working:?}"
    );
    let before = row_fingerprints(&runtime, 0);
    let revision = runtime.cache["thought"].revision;
    publish_working(&mut runtime, &handle, |snapshot| {
        snapshot.items.push(Arc::new(message(
            "answer",
            chat::Role::Assistant,
            "Because the cursor is stale.",
            false,
            13_000,
        )));
    });
    assert_eq!(
        runtime.cache["thought"].revision, revision,
        "the thought itself is unchanged"
    );
    let after = row_fingerprints(&runtime, 0);
    assert_eq!(after[0], before[0], "the prompt keeps its row");
    assert_ne!(after[1], before[1], "the thought's row is drawn again");
    let finished = texts(&runtime, &mut tree);
    assert!(
        finished.iter().any(|text| text.contains("First thought")),
        "{finished:?}"
    );
}

/// The strip spins only while its newest step is the newest thing the
/// agent did, so its kept row is drawn again when a message follows the
/// step, though no step changed.
#[test]
fn a_kept_strip_stops_spinning_when_a_message_follows_its_step() {
    let (mut runtime, handle) = frame_cost::live_runtime(&[
        message("prompt", chat::Role::User, "Read the parser.", false, 0),
        chat::Item {
            id: "read".into(),
            role: chat::Role::Assistant,
            content: ItemContent::Tool {
                name: "Read".into(),
                input: r#"{"file_path":"/project/src/parser.rs"}"#.into(),
                output: String::new(),
                status: chat::ToolStatus::Running,
            },
            started_at: Some(1_000),
            at: Some(1_000),
        },
    ]);
    publish_working(&mut runtime, &handle, |_| {});
    let strip = |rows: &[(TurnPart, u64)]| {
        rows.iter()
            .find(|(part, _)| *part == TurnPart::Steps)
            .expect("a step strip")
            .1
    };
    assert_eq!(
        runtime.strip_status(&runtime.turns[0]),
        Some(chat::ToolStatus::Running.into())
    );
    let before = row_fingerprints(&runtime, 0);
    publish_working(&mut runtime, &handle, |snapshot| {
        snapshot.items.push(Arc::new(message(
            "answer",
            chat::Role::Assistant,
            "Reading it now.",
            false,
            2_000,
        )));
    });
    assert_eq!(
        runtime.strip_status(&runtime.turns[0]),
        Some(disclosure::Status::Working)
    );
    let after = row_fingerprints(&runtime, 0);
    assert_eq!(after[0], before[0], "the prompt keeps its row");
    assert_ne!(strip(&after), strip(&before), "the strip is drawn again");
}

/// Find reaches an exchange through its first row, in one place, whether
/// or not that row is mounted: a long exchange read far below its prompt
/// is found all the same.
#[test]
fn an_exchange_is_found_through_its_first_row_mounted_or_not() {
    use iced::advanced::{
        layout,
        widget::{Operation, Tree},
    };
    struct Anchors(widget::Id, Vec<iced::Rectangle>);
    impl Operation for Anchors {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn custom(
            &mut self,
            _: Option<&widget::Id>,
            _: iced::Rectangle,
            state: &mut dyn std::any::Any,
        ) {
            if let Some(policy) = state.downcast_mut::<virtualized::PlaceholderPolicy>() {
                policy.wanted = Some(self.0.clone());
            }
        }
        fn container(&mut self, id: Option<&widget::Id>, bounds: iced::Rectangle) {
            if id == Some(&self.0) {
                self.1.push(bounds);
            }
        }
    }
    let mut items = vec![message(
        "prompt",
        chat::Role::User,
        "Check every parser.",
        false,
        0,
    )];
    items.extend((0..80).map(|step| {
        message(
            &format!("step-{step}"),
            chat::Role::Assistant,
            &format!("Step {step}: checked the cursor handling."),
            false,
            1_000 + step,
        )
    }));
    let (runtime, _handle) = frame_cost::live_runtime(&items);
    assert_eq!(runtime.turns.len(), 1);
    let turn = &runtime.turns[0];
    let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
    let renderer = crate::app::tests::headless_renderer();
    let mut element = runtime.turn_view(turn, settings, true);
    let mut tree = Tree::new(element.as_widget());
    let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(640.0, f32::INFINITY));
    let height = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits)
        .size()
        .height;
    assert!(height > 2_000.0, "the exchange is {height} tall");
    for top in [0.0, height - 300.0] {
        let viewport = virtualized::Viewport {
            top,
            height: 300.0,
            bottom: false,
        };
        let mut element = runtime.turn_view_in(turn, settings, true, viewport);
        let mut tree = Tree::new(element.as_widget());
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let anchors = operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            Anchors(runtime.find_anchor(&turn.key), Vec::new()),
        );
        assert_eq!(anchors.1.len(), 1, "read from {top}: {:?}", anchors.1);
        assert_eq!(anchors.1[0].y, 0.0, "read from {top}");
    }
}

/// A lone step that stopped an agent names it on its collapsed strip as
/// its open row does, once the daemon says how Claude addresses it, and
/// the drawn turn is redrawn when it learns that.
#[test]
fn a_stopped_agent_is_named_on_its_strip_once_its_address_is_known() {
    let items = vec![chat::Item {
        id: "toolu_stop".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Tool {
            name: "TaskStop".into(),
            input: r#"{"task_id":"a1892b93e88999a7d"}"#.into(),
            output: String::new(),
            status: chat::ToolStatus::Succeeded,
        },
        started_at: Some(1000),
        at: Some(1000),
    }];
    let (mut runtime, _handle) = frame_cost::live_runtime(&items);
    Arc::make_mut(&mut runtime.snapshot)
        .subagents
        .push(chat::Subagent {
            id: "toolu_relocate".into(),
            kind: "general-purpose".into(),
            description: "Relocate the repo".into(),
            status: chat::ToolStatus::Stopped,
            model: None,
            waiting: false,
            detail: String::new(),
            background: true,
            items: Vec::new(),
        });
    let turn = runtime.turns[0].clone();
    assert_eq!(runtime.strip_summary(&turn), "Stopped a background task");
    let before = runtime.turn_fingerprint(&turn, true);
    runtime.agent_addresses =
        Arc::new([("a1892b93e88999a7d".to_owned(), "toolu_relocate".to_owned())].into());
    assert_ne!(before, runtime.turn_fingerprint(&turn, true));
    let name = runtime.listed_agent_name("toolu_relocate").unwrap();
    assert_eq!(runtime.strip_summary(&turn), format!("Stopped {name}"));
}

/// A turn whose one step failed an edit to one file names that file on
/// its collapsed strip as its open row does, from the working directory,
/// with the turn's state after the file's name.
#[test]
fn a_lone_file_step_names_its_file_on_the_collapsed_strip() {
    let items = vec![chat::Item {
        id: "toolu_edit".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Changes {
            changes: vec![chat::FileChange {
                lines: crate::chat::LineOrigin::File,
                path: "/project/src/platform/a.rs".into(),
                kind: chat::ChangeKind::Updated,
                diff: String::new(),
                patch_too_large: false,
            }],
            status: chat::ToolStatus::Failed,
        },
        started_at: Some(1000),
        at: Some(1000),
    }];
    let (runtime, _handle) = frame_cost::live_runtime(&items);
    let turn = runtime.turns[0].clone();
    assert_eq!(
        runtime.strip_summary(&turn),
        "Tried to edit src/platform/a.rs"
    );
}

/// What another turn answers. Until something follows it, the last answer is
/// what a working agent may still go on from, and is drawn as that.
fn next_prompt() -> chat::Item {
    Arc::unwrap_or_clone(super::super::tests::item(
        "next-prompt",
        chat::Role::User,
        super::super::tests::text("Go on"),
    ))
}

#[test]
fn new_turn_activity_keeps_completed_historical_reasoning_retained() {
    let mut items = frame_cost::transcript(3);
    items.push(next_prompt());
    let (mut runtime, _handle) = frame_cost::live_runtime(&items);
    let idle = fingerprints(&runtime, true);
    Arc::make_mut(&mut runtime.snapshot).busy = true;
    assert_eq!(
        idle,
        fingerprints(&runtime, true),
        "all fixture reasoning already has a later final answer"
    );
}

#[test]
fn busy_changes_invalidate_only_turns_containing_reasoning() {
    let mut items = frame_cost::transcript(2);
    items.retain(|item| !matches!(item.content, ItemContent::Text { thinking: true, .. }));
    for (id, role, thinking) in [
        ("reasoning-prompt", chat::Role::User, false),
        ("reasoning", chat::Role::Assistant, true),
    ] {
        items.push(chat::Item {
            id: id.into(),
            role,
            content: ItemContent::Text {
                text: id.into(),
                thinking,
                phase: chat::Phase::Final,
            },
            started_at: None,
            at: None,
        });
    }
    let (mut runtime, _handle) = frame_cost::live_runtime(&items);
    let reasoning = runtime
        .turns
        .iter()
        .map(|turn| {
            turn.prose
                .iter()
                .any(|placed| placed.slot == turn::Slot::Thinking)
        })
        .collect::<Vec<_>>();
    assert_eq!(reasoning.iter().filter(|&&thinking| thinking).count(), 1);
    assert!(
        reasoning.len() >= 3,
        "historical work and the latest reasoning are grouped"
    );
    assert!(runtime.turns.iter().any(|turn| !turn.steps.is_empty()));
    let idle = fingerprints(&runtime, true);
    Arc::make_mut(&mut runtime.snapshot).busy = true;
    let busy = fingerprints(&runtime, true);
    assert_eq!(
        idle.iter()
            .zip(&busy)
            .map(|(idle, busy)| idle != busy)
            .collect::<Vec<_>>(),
        reasoning,
    );
    let thought = runtime
        .snapshot
        .items
        .iter()
        .position(|item| item.id == "reasoning")
        .unwrap();
    assert!(!reasoning_finished(&runtime.snapshot.items, true, thought));
    Arc::make_mut(&mut runtime.snapshot).busy = false;
    assert_eq!(idle, fingerprints(&runtime, true));
    assert!(reasoning_finished(&runtime.snapshot.items, false, thought));

    // Completed historical reasoning keeps its retained presentation when
    // another turn changes the conversation's busy state.
    let mut items = frame_cost::transcript(1);
    items.push(next_prompt());
    let (mut history, _handle) = frame_cost::live_runtime(&items);
    let idle = fingerprints(&history, true);
    Arc::make_mut(&mut history.snapshot).busy = true;
    assert_eq!(idle, fingerprints(&history, true));
}

#[test]
fn copy_feedback_invalidates_only_the_messages_own_turns() {
    let items = (0..3)
        .flat_map(|index| {
            [
                (chat::Role::User, format!("prompt-{index}")),
                (chat::Role::Assistant, format!("answer-{index}")),
            ]
        })
        .map(|(role, id)| chat::Item {
            content: ItemContent::Text {
                text: id.clone(),
                thinking: false,
                phase: chat::Phase::Final,
            },
            id,
            role,
            started_at: None,
            at: None,
        })
        .collect::<Vec<_>>();
    let (mut runtime, _handle) = frame_cost::live_runtime(&items);
    assert_eq!(runtime.turns.len(), 3);
    let changed = |before: &[u64], after: &[u64]| {
        before
            .iter()
            .zip(after)
            .map(|(before, after)| before != after)
            .collect::<Vec<_>>()
    };
    let original = fingerprints(&runtime, true);
    let copied_at = Instant::now();
    runtime.copy_feedback = Some(super::super::text_copy::CopyFeedback {
        key: super::super::text_copy::CopyKey::Item("answer-0".into()),
        refusal: None,
        at: copied_at,
    });
    let first = fingerprints(&runtime, true);
    assert_eq!(changed(&original, &first), [true, false, false]);

    // Repeating Copy refreshes its expiry but draws the same checkmark.
    runtime.copy_feedback = Some(super::super::text_copy::CopyFeedback {
        key: super::super::text_copy::CopyKey::Item("answer-0".into()),
        refusal: None,
        at: copied_at + Duration::from_millis(500),
    });
    assert_eq!(first, fingerprints(&runtime, true));

    // Saying why a copy didn't go through draws something else there.
    runtime.copy_feedback = Some(super::super::text_copy::CopyFeedback {
        key: super::super::text_copy::CopyKey::Item("answer-0".into()),
        refusal: Some(chat::TEXT_COPY_CHANGED.into()),
        at: copied_at,
    });
    let refused = fingerprints(&runtime, true);
    assert_eq!(changed(&first, &refused), [true, false, false]);
    runtime.copy_feedback = Some(super::super::text_copy::CopyFeedback {
        key: super::super::text_copy::CopyKey::Item("answer-0".into()),
        refusal: None,
        at: copied_at,
    });

    // Moving feedback removes one checkmark and adds the other.
    runtime.copy_feedback = Some(super::super::text_copy::CopyFeedback {
        key: super::super::text_copy::CopyKey::Item("answer-1".into()),
        refusal: None,
        at: copied_at,
    });
    let second = fingerprints(&runtime, true);
    assert_eq!(changed(&first, &second), [true, true, false]);
    runtime.copy_feedback = None;
    let cleared = fingerprints(&runtime, true);
    assert_eq!(changed(&second, &cleared), [false, true, false]);
    assert_eq!(original, cleared);

    // An item outside this transcript cannot change any visible badge.
    runtime.copy_feedback = Some(super::super::text_copy::CopyFeedback {
        key: super::super::text_copy::CopyKey::Item("retired-item".into()),
        refusal: None,
        at: copied_at,
    });
    assert_eq!(original, fingerprints(&runtime, true));
}

/// Publishes `items` to `runtime` as a provider frame would.
fn publish(runtime: &mut Runtime, handle: &ClientHandle, items: &[chat::Item], generation: u64) {
    handle.publish_delta_snapshot_for_test(Snapshot {
        generation,
        ready: true,
        items: items.iter().cloned().map(Arc::new).collect(),
        ..Snapshot::default()
    });
    runtime.refresh();
    preparation::drain_fixture(runtime);
}

#[test]
fn prose_only_refresh_keeps_prompt_strings_and_turn_group_allocations() {
    let mut items = frame_cost::transcript(1);
    let (mut runtime, handle) = frame_cost::live_runtime(&items);
    let prompt = runtime.history.entries()[0].text.as_ptr();
    let turns = runtime.turns.as_ptr();
    let prose = runtime.turns.last().unwrap().prose.as_ptr();
    let ItemContent::Text { text, .. } = &mut items.last_mut().unwrap().content else {
        unreachable!()
    };
    text.push_str(" More streamed text.");
    publish(&mut runtime, &handle, &items, 20);
    assert_eq!(
        runtime.history.entries()[0].text.as_ptr(),
        prompt,
        "unchanged history strings are not cloned"
    );
    assert_eq!(
        runtime.turns.as_ptr(),
        turns,
        "unchanged placement is not regrouped"
    );
    assert_eq!(runtime.turns.last().unwrap().prose.as_ptr(), prose);
}

#[test]
fn refresh_reparses_tail_colliding_rewrites_and_invalidates_retained_turns() {
    let body = |prefix: &str| format!("```text\n{}{}\n```\n", prefix.repeat(80), "z".repeat(80));
    let mut items = vec![said("answer", chat::Role::Assistant, body("a"))];
    let (mut runtime, handle) = frame_cost::live_runtime(&items);
    let before = fingerprints(&runtime, true);
    let token = runtime.cache["answer"].token;
    let revision = runtime.cache["answer"].revision;
    // A new immutable Arc with identical content keeps its prepared presentation.
    publish(&mut runtime, &handle, &items, 1);
    assert_eq!(revision, runtime.cache["answer"].revision);
    assert_eq!(before, fingerprints(&runtime, true));
    items[0].content = ItemContent::Text {
        text: body("b"),
        thinking: false,
        phase: chat::Phase::Final,
    };
    assert_eq!(token, super::super::ChangeToken::of(&items[0].content));
    publish(&mut runtime, &handle, &items, 2);
    assert_ne!(before, fingerprints(&runtime, true));
    let codes = |runtime: &Runtime| {
        let mut codes = Vec::new();
        syntax_fences::for_each_fence(runtime.cache["answer"].markdown.items(), &mut |_, code| {
            codes.push(code.to_owned());
        });
        codes
    };
    assert_eq!(
        codes(&runtime),
        vec![format!("{}{}\n", "b".repeat(80), "z".repeat(80))]
    );
    // Rewriting an earlier prefix and appending is not an incremental append either.
    items[0].content = ItemContent::Text {
        text: format!("{}\nMore", body("c")),
        thinking: false,
        phase: chat::Phase::Final,
    };
    publish(&mut runtime, &handle, &items, 3);
    assert_eq!(
        codes(&runtime),
        vec![format!("{}{}\n", "c".repeat(80), "z".repeat(80))]
    );
}

#[test]
fn refresh_replaces_expanded_tool_text_after_a_tail_colliding_rewrite() {
    let mut items = vec![chat::Item {
        id: "tool".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Tool {
            name: "shell".into(),
            input: "ls".into(),
            output: format!("{}{}", "a".repeat(80), "z".repeat(80)),
            status: chat::ToolStatus::Succeeded,
        },
        started_at: None,
        at: None,
    }];
    let (mut runtime, handle) = frame_cost::live_runtime(&items);
    runtime.expanded.edit().insert("tool".into());
    // First update creates the expanded presentation.
    if let ItemContent::Tool { input, .. } = &mut items[0].content {
        *input = "pwd".into();
    }
    publish(&mut runtime, &handle, &items, 1);
    let token = runtime.cache["tool"].token;
    let before = fingerprints(&runtime, true);
    let expected = format!("{}{}", "b".repeat(80), "z".repeat(80));
    if let ItemContent::Tool { output, .. } = &mut items[0].content {
        *output = expected.clone();
    }
    assert_eq!(token, super::super::ChangeToken::of(&items[0].content));
    publish(&mut runtime, &handle, &items, 2);
    assert_eq!(
        runtime.cache["tool"]
            .tool_output
            .as_ref()
            .unwrap()
            .text
            .as_ref(),
        expected
    );
    assert_ne!(before, fingerprints(&runtime, true));
}

#[test]
fn image_handle_changes_invalidate_retained_turns_even_without_a_loading_frame() {
    let items = vec![chat::Item {
        id: "image".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Image {
            path: "/image.png".into(),
            description: "Image".into(),
            reference: None,
            steered: false,
        },
        started_at: None,
        at: None,
    }];
    let (mut runtime, _) = frame_cost::live_runtime(&items);
    let cached = runtime.cache.edit().get_mut("image").unwrap();
    cached.image_source = None;
    cached.image = Some(iced::widget::image::Handle::from_rgba(1, 1, vec![0; 4]));
    let before = fingerprints(&runtime, true);
    runtime.cache.edit().get_mut("image").unwrap().image =
        Some(iced::widget::image::Handle::from_rgba(1, 1, vec![255; 4]));
    assert_ne!(before, fingerprints(&runtime, true));
}

#[test]
fn tool_heartbeats_and_elapsed_seconds_do_not_rebuild_the_running_turn() {
    let mut items = vec![chat::Item {
        id: "tool".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Tool {
            name: "Bash".into(),
            input: "sleep 5".into(),
            output: String::new(),
            status: chat::ToolStatus::Running,
        },
        started_at: Some(1000),
        at: Some(1500),
    }];
    let (mut runtime, handle) = frame_cost::live_runtime(&items);
    let action = runtime.row_target(&runtime.snapshot.items[0]);
    let t0 = std::time::Instant::now();
    runtime.set_source_clock(Some(chat::client::SourceClock::for_test(2500, t0)));
    let fingerprint = runtime.turn_fingerprint(&runtime.turns[0], true);
    items[0].at = Some(1800);
    publish(&mut runtime, &handle, &items, 1);
    items[0].at = Some(1850);
    publish(&mut runtime, &handle, &items, 2);
    assert!(Arc::ptr_eq(
        runtime.action_item(&action).expect("retained step owner"),
        &runtime.snapshot.items[0],
    ));
    // Advancing the source clock across second boundaries keeps the turn
    // fingerprint completely invariant while running (ElapsedLabel ticks live).
    runtime.set_source_clock(Some(chat::client::SourceClock::for_test(2900, t0)));
    assert_eq!(
        fingerprint,
        runtime.turn_fingerprint(&runtime.turns[0], true)
    );
    runtime.set_source_clock(Some(chat::client::SourceClock::for_test(15_000, t0)));
    assert_eq!(
        fingerprint,
        runtime.turn_fingerprint(&runtime.turns[0], true)
    );
    if let ItemContent::Tool { status, .. } = &mut items[0].content {
        *status = chat::ToolStatus::Succeeded;
    }
    items[0].at = Some(3500);
    publish(&mut runtime, &handle, &items, 3);
    assert!(
        runtime.action_item(&action).is_none(),
        "changed tool status invalidates the old action"
    );
    let settled = runtime.turn_fingerprint(&runtime.turns[0], true);
    assert_ne!(
        fingerprint, settled,
        "a tool's settled status and duration still invalidate its turn",
    );
    runtime.set_source_clock(Some(chat::client::SourceClock::for_test(60_000, t0)));
    assert_eq!(
        settled,
        runtime.turn_fingerprint(&runtime.turns[0], true),
        "completed durations stay fixed",
    );
}

#[test]
fn retained_timestamp_action_is_scoped_to_its_unique_transcript_row() {
    let item = chat::Item {
        id: "shared".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Text {
            text: "Original answer".into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
        started_at: Some(1_000),
        at: Some(1_100),
    };
    let (mut runtime, handle) = frame_cost::live_runtime(&[item]);
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    let child = native_child_fixture();
    let child_id = child.id.clone();
    snapshot.subagents.push(child);
    handle.publish_delta_snapshot_for_test(snapshot);
    runtime.refresh();
    let action = runtime.row_target(&runtime.snapshot.items[0]);

    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    Arc::make_mut(&mut snapshot.items[0]).at = Some(1_200);
    snapshot.subagents[0].items = vec![snapshot.items[0].clone()];
    handle.publish_delta_snapshot_for_test(snapshot);
    runtime.refresh();
    assert!(runtime.action_item(&action).is_some());
    let target = runtime.target;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    drop(app.handle_chat_ui(Action::SelectSubagent(target, Some(child_id))));
    assert!(
        app.chat_runtime_mut(target)
            .unwrap()
            .action_item(&action)
            .is_none()
    );
    drop(app.handle_chat_ui(Action::SelectSubagent(target, None)));

    let runtime = app.chat_runtime_mut(target).unwrap();
    let second_action = runtime.row_target(&runtime.snapshot.items[0]);
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    Arc::make_mut(&mut snapshot.items[0]).at = Some(1_300);
    handle.publish_delta_snapshot_for_test(snapshot);
    runtime.refresh();
    assert!(runtime.action_item(&second_action).is_some());

    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot
        .items
        .push(Arc::new(snapshot.items[0].as_ref().clone()));
    handle.publish_snapshot_for_test(snapshot);
    runtime.refresh();
    assert!(runtime.action_item(&second_action).is_none());
}

#[test]
fn retained_timestamp_action_refuses_a_coalesced_copy_source_change() {
    let item = chat::Item {
        id: "source-change".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Text {
            text: "One excerpt".into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
        started_at: Some(1_000),
        at: Some(1_100),
    };
    let (mut runtime, handle) = frame_cost::live_runtime(&[item]);
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.text_copy_sources.conversation = vec![Some(chat::TextCopySource {
        cache: uuid::Uuid::new_v4(),
        scope: chat::TextCopyScope::Conversation,
        token: 1,
        revision: 1,
        bytes: 11,
    })];
    handle.publish_delta_snapshot_for_test(snapshot);
    runtime.refresh();
    let action = runtime.row_target(&runtime.snapshot.items[0]);

    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.text_copy_sources.conversation[0]
        .as_mut()
        .unwrap()
        .token = 2;
    handle.publish_delta_snapshot_for_test(snapshot);

    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    Arc::make_mut(&mut snapshot.items[0]).at = Some(1_200);
    handle.publish_delta_snapshot_for_test(snapshot);
    assert!(handle.known_timestamp_update(&runtime.snapshot.items[0], &handle.snapshot().items[0]));
    runtime.refresh();
    assert!(runtime.action_item(&action).is_none());
}

#[test]
fn quiet_coordination_and_child_tool_rows_keep_stable_fingerprints_while_running() {
    let item = chat::Item {
        id: "quiet-call".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Tool {
            name: "Task".into(),
            input: r#"{"prompt":"Inspect the changes","subagent_type":"Explore"}"#.into(),
            output: String::new(),
            status: chat::ToolStatus::Running,
        },
        started_at: Some(1_000),
        at: Some(1_500),
    };
    let (mut runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
    assert!(
        runtime.turns[0].steps.is_empty(),
        "coordination cards render among prose"
    );
    let t0 = std::time::Instant::now();
    runtime.set_source_clock(Some(chat::client::SourceClock::for_test(2_500, t0)));
    let initial = runtime.turn_fingerprint(&runtime.turns[0], true);
    runtime.set_source_clock(Some(chat::client::SourceClock::for_test(12_000, t0)));
    assert_eq!(
        initial,
        runtime.turn_fingerprint(&runtime.turns[0], true),
        "live elapsed seconds must not invalidate coordination row fingerprints"
    );
    let mut agent = native_child_fixture();
    agent.items = vec![Arc::new(item.clone())];
    let running_rev = runtime.child_item_revision(&agent, 0, &item, &runtime.cache[&item.id], true);
    let mut waiting = item;
    if let ItemContent::Tool { status, .. } = &mut waiting.content {
        *status = chat::ToolStatus::Waiting;
    }
    let waiting_rev =
        runtime.child_item_revision(&agent, 0, &waiting, &runtime.cache[&waiting.id], true);
    assert_ne!(
        running_rev, waiting_rev,
        "transitioning from running to waiting must invalidate the child row"
    );
    runtime.set_source_clock(Some(chat::client::SourceClock::for_test(90_000, t0)));
    assert_eq!(
        waiting_rev,
        runtime.child_item_revision(&agent, 0, &waiting, &runtime.cache[&waiting.id], true),
        "background waiting retains its observed work interval"
    );
}

/// A streaming answer is the only exchange that changes, so it is the
/// only one drawn again; the ones above it keep what they drew.
#[test]
fn only_the_streaming_exchange_is_drawn_again() {
    let mut items = frame_cost::transcript(3);
    let (mut runtime, handle) = frame_cost::live_runtime(&items);
    let before = fingerprints(&runtime, true);
    assert!(before.len() >= 3);
    let last = items.len() - 1;
    let ItemContent::Text { text, .. } = &mut items[last].content else {
        unreachable!()
    };
    text.push_str(" and one more word");
    publish(&mut runtime, &handle, &items, 1);
    let after = fingerprints(&runtime, true);
    assert_eq!(before[..before.len() - 1], after[..after.len() - 1]);
    assert_ne!(before.last(), after.last());
    // A republished snapshot with nothing new changes nothing.
    publish(&mut runtime, &handle, &items, 2);
    assert_eq!(fingerprints(&runtime, true), after);
}

/// Anything a retained exchange draws besides its items is part of what
/// decides whether it is drawn again.
#[test]
fn an_exchange_is_drawn_again_when_its_presentation_changes() {
    let items = frame_cost::transcript(1);
    let (mut runtime, _handle) = frame_cost::live_runtime(&items);
    let strip = runtime
        .turns
        .iter()
        .position(|turn| !turn.steps.is_empty())
        .expect("a group with steps");
    let fingerprint = |runtime: &Runtime, dark| fingerprints(runtime, dark)[strip];
    let light = fingerprint(&runtime, false);
    assert_ne!(light, fingerprint(&runtime, true), "the appearance");
    let key = runtime.turns[strip].key.clone();
    let open = runtime
        .opened
        .get(&key)
        .copied()
        .unwrap_or(runtime.tool_groups_expanded);
    runtime.opened.edit().insert(key, !open);
    let toggled = fingerprint(&runtime, false);
    assert_ne!(light, toggled, "the strip opening or closing");
    runtime.set_syntax_theme(crate::settings::SyntaxTheme::SolarizedDark);
    assert_ne!(toggled, fingerprint(&runtime, false), "the syntax theme");
}

/// Open details own their content, and remain reusable until a rendered
/// input changes. Disclosure itself must change that key.
#[test]
fn an_open_steps_retained_key_changes_once_for_its_disclosure() {
    let items = frame_cost::transcript(1);
    let (mut runtime, _handle) = frame_cost::live_runtime(&items);
    let strip = runtime
        .turns
        .iter()
        .position(|turn| !turn.steps.is_empty())
        .expect("a group with steps");
    let closed = runtime.turn_fingerprint(&runtime.turns[strip], true);
    let step = runtime.turns[strip].steps[0].index;
    runtime
        .expanded
        .edit()
        .insert(runtime.snapshot.items[step].id.clone());
    let opened = runtime.turn_fingerprint(&runtime.turns[strip], true);
    assert_ne!(closed, opened);
    assert_eq!(
        opened,
        runtime.turn_fingerprint(&runtime.turns[strip], true)
    );
}

/// Every kind of Markdown block an answer can hold is drawn by the
/// transcript's own renderer, including those inside lists and quotes.
#[test]
fn every_markdown_block_is_drawn() {
    let cached = CachedItem::new(
        &ItemContent::Text {
            text: "# Title\n\nA [link](https://example.com) and `code`.\n\n\
                       - one\n- [x] done\n\n3. three\n4. four\n\n> quoted\n>\n> ```sh\n> ls\n> ```\n\n\
                       ---\n\n| a | b |\n|:-:|--:|\n| 1 | 2 |\n\n![alt](image.png)\n\n\
                       ```rust\nfn main() {}\n```\n"
                .into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
        crate::settings::SyntaxTheme::Auto,
    );
    assert_eq!(
        cached.fences.len(),
        2,
        "the quoted fence and the top-level one"
    );
    let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
    let renderer = crate::app::tests::headless_renderer();
    let mut element = prose::view(
        &cached,
        settings,
        Target {
            card: CardId::new(),
            generation: 0,
        },
        None,
    );
    let mut tree = iced::advanced::widget::Tree::new(&element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &iced::advanced::layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, 4_000.0)),
    );
    // Heading, paragraph, both lists, the quote, the rule, the table, the
    // image and the fence, each laid out with room of its own.
    assert_eq!(node.children().len(), 9);
    assert!(
        node.children()
            .iter()
            .all(|block| block.size().width > 0.0 && block.size().height > 0.0)
    );
}

#[test]
fn up_reaches_the_queue_from_an_empty_draft_and_alt_up_from_anywhere() {
    use keyboard::Modifiers;
    use keyboard::key::Named;
    for (named, modifiers, empty, expected) in [
        (Named::ArrowUp, Modifiers::empty(), true, true),
        (Named::ArrowUp, Modifiers::empty(), false, false),
        (Named::ArrowUp, Modifiers::ALT, false, true),
        (Named::ArrowUp, Modifiers::ALT, true, true),
        // Selecting upward and jumping the caret stay the editor's.
        (Named::ArrowUp, Modifiers::SHIFT, true, false),
        (Named::ArrowUp, Modifiers::CTRL, true, false),
        (
            Named::ArrowUp,
            Modifiers::ALT | Modifiers::SHIFT,
            true,
            false,
        ),
        (Named::ArrowDown, Modifiers::ALT, true, false),
    ] {
        assert_eq!(
            queue_key(&key(named, modifiers), empty),
            expected,
            "{named:?} {modifiers:?} empty={empty}"
        );
    }
    let mut unfocused = key(Named::ArrowUp, Modifiers::empty());
    unfocused.status = text_editor::Status::Active;
    assert!(!queue_key(&unfocused, true));
}

/// Ctrl+Up, Cmd+Up on macOS, takes every waiting message back, with or without a draft;
/// with Shift it stays the editor's selection, and other arrows and
/// modifiers keep what they do.
#[test]
fn ctrl_up_takes_back_the_whole_queue() {
    use keyboard::Modifiers;
    use keyboard::key::Named;
    for (named, modifiers, expected) in [
        (Named::ArrowUp, Modifiers::COMMAND, true),
        (Named::ArrowUp, Modifiers::COMMAND | Modifiers::SHIFT, false),
        (Named::ArrowUp, Modifiers::COMMAND | Modifiers::ALT, false),
        (Named::ArrowUp, Modifiers::CTRL | Modifiers::LOGO, false),
        (Named::ArrowUp, Modifiers::ALT, false),
        (Named::ArrowUp, Modifiers::empty(), false),
        (Named::ArrowDown, Modifiers::COMMAND, false),
    ] {
        assert_eq!(
            queue_all_key(&key(named, modifiers)),
            expected,
            "{named:?} {modifiers:?}"
        );
    }
    let mut unfocused = key(Named::ArrowUp, Modifiers::COMMAND);
    unfocused.status = text_editor::Status::Active;
    assert!(!queue_all_key(&unfocused));
}

/// Several messages read as a heading that counts them and the messages
/// themselves, with no keyboard hint; folded, it keeps the heading, the
/// message that goes first and Send now.
#[test]
fn the_queue_heading_counts_and_folds_its_messages() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.busy = true;
    snapshot.capabilities.queue_remove = true;
    snapshot.capabilities.send_queued_now = true;
    snapshot.queued_messages = vec![
        chat::QueuedMessage::new("a".into(), "Check the build".into()),
        chat::QueuedMessage::new("b".into(), "Then the docs".into()),
    ];
    let size = iced::Size::new(600.0, 400.0);
    let open = texts(&mut runtime.queue_view(false, true, 900.0).unwrap(), size);
    for expected in [
        "2 queued",
        "Check the build",
        "Then the docs",
        "Send all now",
    ] {
        assert!(
            open.iter().any(|text| text == expected),
            "{expected} in {open:?}"
        );
    }
    assert!(
        !open.iter().any(|text| text.contains('↑')),
        "no keyboard hint in {open:?}"
    );
    let renderer = crate::app::tests::headless_renderer();
    let mut element = runtime.queue_view(false, true, 900.0).unwrap();
    let (tree, node) = laid_out(&mut element, &renderer, size);
    let accessible = element.as_widget().a11y_nodes(
        iced::advanced::Layout::new(&node),
        &tree,
        iced::mouse::Cursor::Unavailable,
    );
    let labels: Vec<_> = a11y_nodes(&accessible)
        .filter_map(|node| node.node().label().map(str::to_owned))
        .collect();
    assert!(
        labels.iter().any(|label| label == "Hide the queue"),
        "{labels:?}"
    );
    let open_height = node.size().height;
    drop(element);

    runtime.queue_collapsed = true;
    let folded = texts(&mut runtime.queue_view(false, true, 900.0).unwrap(), size);
    assert!(folded.iter().any(|text| text == "2 queued"));
    assert!(
        folded.iter().any(|text| text == "Check the build"),
        "folded, the queue shows what goes first: {folded:?}"
    );
    assert!(!folded.iter().any(|text| text.contains("Then the docs")));
    let mut element = runtime.queue_view(false, true, 900.0).unwrap();
    let (tree, node) = laid_out(&mut element, &renderer, size);
    assert!(node.size().height < open_height);
    let accessible = element.as_widget().a11y_nodes(
        iced::advanced::Layout::new(&node),
        &tree,
        iced::mouse::Cursor::Unavailable,
    );
    let labels: Vec<_> = a11y_nodes(&accessible)
        .filter_map(|node| node.node().label().map(str::to_owned))
        .collect();
    assert!(
        labels.iter().any(|label| label == "Show the queue"),
        "{labels:?}"
    );
    assert!(
        labels.iter().any(|label| label.starts_with("Send")),
        "Send now stays while folded: {labels:?}"
    );
}

fn press(modifiers: keyboard::Modifiers, focused: bool) -> text_editor::KeyPress {
    let mut press = key(keyboard::key::Named::Enter, modifiers);
    if !focused {
        press.status = text_editor::Status::Active;
    }
    press
}

/// A press of `named`, which is what routing reads; the physical key
/// is not.
fn key(named: keyboard::key::Named, modifiers: keyboard::Modifiers) -> text_editor::KeyPress {
    let key = keyboard::Key::Named(named);
    text_editor::KeyPress {
        modified_key: key.clone(),
        key,
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Enter),
        modifiers,
        text: None,
        status: text_editor::Status::Focused { is_hovered: false },
        repeat: false,
        composing: false,
    }
}

/// With the list open the keys a reader picks with go to it, and Enter
/// goes to it only when choosing still changes something; otherwise it
/// sends, or edits, exactly as it would with no list.
#[test]
fn an_open_list_takes_only_the_keys_it_answers_to() {
    use keyboard::key::Named;
    let target = Target {
        card: CardId::new(),
        generation: 1,
    };
    let source = Arc::new(completion::Source {
        revision: 1,
        token: completion::Token::at(
            "$com",
            text_editor::Position { line: 0, column: 4 },
            &['$'],
            || false,
        )
        .unwrap(),
    });
    let list = |enter_chooses| OpenList {
        choice: completion::Choice {
            source: Arc::clone(&source),
            insertion: "$commits".into(),
        },
        enter_chooses,
    };
    let none = keyboard::Modifiers::empty();
    let send = Some(PromptMode::Send);
    let route = |named, modifiers, open: &OpenList| {
        let press = key(named, modifiers);
        let send = submit_chord(&press, send, None, true).map(|mode| Action::Submit(target, mode));
        completion_action(target, &press, open, send)
    };

    assert!(matches!(
        route(Named::ArrowDown, none, &list(false)),
        Some(Action::CompletionMove(_, true))
    ));
    assert!(matches!(
        route(Named::ArrowUp, none, &list(false)),
        Some(Action::CompletionMove(_, false))
    ));
    assert!(matches!(
        route(Named::Escape, none, &list(false)),
        Some(Action::CompletionDismiss(_))
    ));
    // Tab always chooses, and does nothing else if the row is gone when
    // it lands.
    assert!(matches!(
        route(Named::Tab, none, &list(false)),
        Some(Action::Complete(_, choice, None))
            if choice.insertion == "$commits" && Arc::ptr_eq(&choice.source, &source)
    ));
    // Enter chooses only when the list says it would change the word, and
    // carries the ordinary send action for when the word is fully spelled.
    assert!(matches!(
        route(Named::Enter, none, &list(true)),
        Some(Action::Complete(_, choice, Some(otherwise)))
            if choice.insertion == "$commits"
                && Arc::ptr_eq(&choice.source, &source)
                && matches!(*otherwise, Action::Submit(_, PromptMode::Send))
    ));
    assert!(route(Named::Enter, none, &list(false)).is_none());
    // Where Enter breaks the line, that is what it falls back to.
    let press = key(Named::Enter, none);
    assert!(matches!(
        completion_action(target, &press, &list(true), None),
        Some(Action::Complete(_, _, Some(otherwise)))
            if matches!(
                *otherwise,
                Action::Composer(_, text_editor::Action::Edit(text_editor::Edit::Enter))
            )
    ));
    // Chords reach past the list, to sending and to the editor.
    for (named, modifiers) in [
        (Named::Enter, keyboard::Modifiers::COMMAND),
        (Named::Enter, keyboard::Modifiers::SHIFT),
        (Named::Tab, keyboard::Modifiers::SHIFT),
        (Named::ArrowDown, keyboard::Modifiers::ALT),
    ] {
        assert!(
            route(named, modifiers, &list(true)).is_none(),
            "{named:?} with {modifiers:?}"
        );
    }
    // Keys the list does not answer to stay with the editor.
    assert!(route(Named::ArrowLeft, none, &list(true)).is_none());
}

/// The composer is the product's primary input: the chords must reach the
/// send controls, and nothing else may submit a half-written message.
#[test]
fn the_modified_chord_submits_under_either_preference() {
    let send = Some(PromptMode::Send);
    let queue = Some(PromptMode::Queue);

    for enter_sends in [true, false] {
        assert_eq!(
            submit_chord(
                &press(keyboard::Modifiers::COMMAND, true),
                send,
                None,
                enter_sends
            ),
            send,
            "Ctrl+Enter must keep sending whichever key the preference favours"
        );
        assert_eq!(
            submit_chord(
                &press(
                    keyboard::Modifiers::COMMAND | keyboard::Modifiers::SHIFT,
                    true
                ),
                send,
                queue,
                enter_sends
            ),
            queue
        );
        // No alternate mode on offer: the chord falls back to editing.
        assert_eq!(
            submit_chord(
                &press(
                    keyboard::Modifiers::COMMAND | keyboard::Modifiers::SHIFT,
                    true
                ),
                send,
                None,
                enter_sends
            ),
            None
        );
        for modifiers in [
            // Shift+Enter is the line break under either preference, so
            // there is one keystroke that always means the same thing.
            keyboard::Modifiers::SHIFT,
            keyboard::Modifiers::ALT,
            keyboard::Modifiers::COMMAND | keyboard::Modifiers::ALT,
        ] {
            assert_eq!(
                submit_chord(&press(modifiers, true), send, queue, enter_sends),
                None,
                "{modifiers:?} must edit the draft rather than submit it"
            );
        }
        // The binding is offered every key press in the window.
        assert_eq!(
            submit_chord(
                &press(keyboard::Modifiers::COMMAND, false),
                send,
                queue,
                enter_sends
            ),
            None
        );
        // Nothing to submit: the chord falls back to inserting a line.
        assert_eq!(
            submit_chord(
                &press(keyboard::Modifiers::COMMAND, true),
                None,
                None,
                enter_sends
            ),
            None
        );
    }
}

/// The preference is the whole point of the setting: it has to change what
/// a bare Enter does and nothing else.
#[test]
fn a_bare_enter_submits_only_when_the_preference_asks() {
    let send = Some(PromptMode::Send);
    assert_eq!(
        submit_chord(
            &press(keyboard::Modifiers::default(), true),
            send,
            None,
            true
        ),
        send
    );
    assert_eq!(
        submit_chord(
            &press(keyboard::Modifiers::default(), true),
            send,
            None,
            false
        ),
        None
    );
    // Even when Enter sends, an unfocused composer must not answer for a
    // key press meant for another widget.
    assert_eq!(
        submit_chord(
            &press(keyboard::Modifiers::default(), false),
            send,
            None,
            true
        ),
        None
    );
}

/// Waiting only on what it left running, an agent that takes messages mid-turn
/// takes what is queued too: the composer offers one way to send, also for a
/// message taken back from the queue. One that takes none still queues.
#[test]
fn an_agent_waiting_on_background_work_is_sent_to_one_way() {
    let (mut runtime, _handle) = furnished_runtime();
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.busy = true;
    snapshot.detail = "Working".into();
    snapshot.capabilities.queue = true;
    snapshot.capabilities.steer = true;
    assert_eq!(
        runtime.submit_modes(),
        [PromptMode::Steer, PromptMode::Queue]
    );
    Arc::make_mut(&mut runtime.snapshot).detail = chat::WAITING_ON_BACKGROUND_WORK.into();
    assert_eq!(runtime.submit_modes(), [PromptMode::Steer]);
    assert!(
        runtime.can_submit(PromptMode::Queue),
        "the keyboard still queues"
    );
    runtime.resend = Some(PromptMode::Queue);
    assert_eq!(runtime.submit_modes(), [PromptMode::Steer]);
    // A permission mode chosen meanwhile begins with the next turn, which a
    // message can still wait for.
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.permission_mode = Some("default".into());
    snapshot.next_permission_mode = Some("plan".into());
    assert_eq!(
        runtime.submit_modes(),
        [PromptMode::Queue, PromptMode::Steer]
    );
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.next_permission_mode = None;
    snapshot.capabilities.steer = false;
    assert_eq!(runtime.submit_modes(), [PromptMode::Queue]);
}

/// The submit control's tooltip names the chord bound to it and, while a
/// turn runs, the Shift chord for the other way of sending, which has no
/// button of its own; otherwise that keyboard path stays invisible.
#[test]
fn submit_tooltips_name_the_chord_the_preference_bound() {
    let primary = crate::settings::ModifierNames::CURRENT.primary;
    let shifted = crate::interaction::printed_here("Ctrl+Shift+Enter", "⇧⌘↩");
    for (mode, alternate, enter_sends, chord, instead) in [
        (PromptMode::Send, None, true, "Enter".to_owned(), None),
        (
            PromptMode::Send,
            None,
            false,
            format!("{primary}+Enter"),
            None,
        ),
        (
            PromptMode::Steer,
            Some(PromptMode::Queue),
            true,
            "Enter".to_owned(),
            Some("Send when it's done"),
        ),
        (
            PromptMode::Queue,
            Some(PromptMode::Steer),
            false,
            format!("{primary}+Enter"),
            Some("Send while it works"),
        ),
        (PromptMode::Queue, None, true, "Enter".to_owned(), None),
    ] {
        let (_, tip) = submit_control(mode, alternate, enter_sends, false, None);
        assert_eq!(
            tip.shortcut_chord(),
            Some(&crate::interaction::KeyChord::new(chord.as_str())),
            "{mode:?} is bound to {chord} but reads {:?}",
            tip.plain()
        );
        let plain = tip.plain();
        match instead {
            Some(label) => assert!(
                plain.contains(label) && plain.contains(shifted),
                "{mode:?} names {label} on {shifted}: {plain:?}"
            ),
            None => assert!(!plain.contains(shifted), "{plain:?}"),
        }
    }
}

/// An empty composer in a refused conversation, read-only or not, says why
/// it sends nothing rather than inviting a message or staying blank. Only a
/// conversation changing hands leaves it blank.
#[test]
fn an_empty_refused_composer_says_why_it_cannot_send() {
    use blocked_recovery::Reopen;
    for (reopen, fresh, expected) in [
        (
            Reopen::AfterRestart,
            false,
            "Messages can be sent once this chat reopens",
        ),
        (
            Reopen::UpdateRecovery,
            false,
            "Messages can be sent once this chat reopens",
        ),
        (
            Reopen::UpdateStopped,
            false,
            "Press Try again to send a message",
        ),
        (Reopen::Unproven, true, "Start a new chat to send a message"),
        (Reopen::Unproven, false, "This chat can't take new messages"),
    ] {
        let unsendable = Some(reopen.unsendable(fresh));
        assert_eq!(
            composer_hint(
                false,
                unsendable,
                false,
                Some(PromptMode::Send),
                false,
                false
            ),
            expected,
            "{reopen:?}"
        );
        // The main agent's own label doesn't hide the refusal either.
        assert_eq!(
            composer_hint(
                false,
                unsendable,
                true,
                Some(PromptMode::Send),
                false,
                false
            ),
            expected,
            "{reopen:?}"
        );
        assert_eq!(
            composer_hint(
                true,
                unsendable,
                false,
                Some(PromptMode::Send),
                false,
                false
            ),
            "",
            "{reopen:?}"
        );
    }
    assert_eq!(
        composer_hint(false, None, false, Some(PromptMode::Send), false, false),
        "Message"
    );
    assert_eq!(
        composer_hint(false, None, true, Some(PromptMode::Send), false, false),
        "Message main agent"
    );
}

/// A chip the reader cannot read is worse than no chip: the point of it is
/// to confirm which file they just sent.
#[test]
fn an_attachment_is_named_by_something_a_reader_recognises() {
    assert_eq!(
        Runtime::attachment_label("/home/reader/holiday/beach.png", "Image attachment"),
        "beach.png",
        "a file on disk is identified by its name, not the browsing above it"
    );
    assert_eq!(
        Runtime::attachment_label("data:image/png;base64,iVBORw0KGgoAAAANSUhEUg", "Diagram"),
        "Diagram",
        "an inline payload has no name, so the description has to carry it"
    );
    assert_eq!(
        Runtime::attachment_label("data:image/png;base64,iVBORw0KGgoAAAANSUhEUg", ""),
        "Attachment",
        "a payload no provider described still needs a readable label"
    );
}

fn scroll(from_top: f32, content: f32, window: f32) -> Scroll {
    Scroll::new(from_top, content, window)
}

/// History arrives by gesture now, so the two ends of the loaded window
/// are the pagination control: a reader who has reached one has to be
/// recognised as having reached it, and one in the middle must not be.
#[test]
fn reaching_an_end_of_the_transcript_is_what_asks_for_more_of_it() {
    let middle = scroll(500.0, 2_000.0, 400.0);
    assert!(
        !middle.at_top(),
        "the middle of a transcript is not its top"
    );
    assert!(!middle.at_bottom());

    // A wheel notch settles short of an exact end, and that still counts.
    assert!(scroll(PAGE_REACH - 1.0, 2_000.0, 400.0).at_top());
    assert!(scroll(1_600.0 - PAGE_REACH + 1.0, 2_000.0, 400.0).at_bottom());

    // A transcript shorter than its pane cannot be scrolled at all, so
    // both ends are reached: with no gesture available, the page has to
    // arrive without one.
    let short = scroll(0.0, 200.0, 400.0);
    assert!(short.at_top() && short.at_bottom());
}

#[test]
fn scrollable_short_pages_have_separate_pagination_edges() {
    for travel in [0.01, 1.0, 24.0, 48.0, 96.0] {
        let content = 400.0 + travel;
        let top = scroll(0.0, content, 400.0);
        assert!(top.at_top() && !top.at_bottom());
        let bottom = scroll(content - 400.0, content, 400.0);
        assert!(bottom.at_bottom() && !bottom.at_top());
        let middle = scroll((content - 400.0) * 0.5, content, 400.0);
        assert!(!middle.at_top() && !middle.at_bottom());
    }
}

/// A question's own prose and the command or payload it is about read as
/// two different things, so the surface has to be handed them separately
/// - but only where the provider drew the line itself.
#[test]
fn a_question_is_split_only_where_the_provider_drew_a_boundary() {
    assert_eq!(
        question_and_context("Claude wants to run a command.\n\n{\"cmd\":\"rm -rf .\"}\nIn: /tmp"),
        (
            "Claude wants to run a command.",
            "{\"cmd\":\"rm -rf .\"}\nIn: /tmp"
        )
    );
    assert_eq!(
        question_and_context("Codex wants to apply a patch.\n```diff\n-old\n+new\n```"),
        ("Codex wants to apply a patch.", "-old\n+new")
    );
    // The case this rule exists for: a sentence that ran over two lines
    // is one sentence, and setting its second half as an argv would be a
    // lie about what the provider said.
    assert_eq!(
        question_and_context(
            "Claude wants to run a command in a directory\nit has not been given access to."
        ),
        (
            "Claude wants to run a command in a directory\nit has not been given access to.",
            ""
        )
    );
    assert_eq!(
        question_and_context("Codex is waiting for your answer."),
        ("Codex is waiting for your answer.", "")
    );
    // A description that is nothing but material leaves the request's own
    // title as the whole question.
    assert_eq!(
        question_and_context("```\ngit push --force\n```"),
        ("", "git push --force")
    );
}

/// What a request in the conversation shows of `description`, above its
/// answers.
fn request_texts(description: &str) -> Vec<String> {
    let (mut runtime, handle) = frame_cost::live_runtime(&[]);
    publish_working(&mut runtime, &handle, |snapshot| {
        snapshot.requests = vec![chat::Request {
            kind: chat::RequestKind::Consent,
            id: "asked".into(),
            title: "Asked".into(),
            description: description.into(),
            fields: vec![],
            actions: vec![choice("accept"), choice("decline")],
            subject: None,
        }];
    });
    let renderer = crate::app::tests::headless_renderer();
    let mut element = runtime.requests_view(true, true, 960.0, 900.0, None);
    let (mut tree, node) = laid_out(&mut element, &renderer, iced::Size::new(960.0, 900.0));
    operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        TextsAndProse::default(),
    )
    .0
}

/// Only a language cagents writes is markup. Whatever else a fence's line
/// says, and a fence around nothing, is shown as it was sent.
#[test]
fn a_request_shows_its_text_whole() {
    for description in [
        "Continue?\n```production\nok\n```",
        "Continue?\n```sh then restart\nok\n```",
        "Continue?\n```text production\n```",
        "Continue?\n```sh\n```",
        "Continue?\n```\n  \n```",
        "Continue?\n```production\nok",
        "Continue?\n```production\nok\n```\nThen:\n```sh\nls\n```",
        "Continue?\n\n```production\nfirst\n\nsecond\n```",
        "```production\nok\n```",
    ] {
        let shown = request_texts(description);
        assert!(
            shown.iter().any(|text| text == description),
            "{description:?}: {shown:?}"
        );
    }
}

/// A block whose fence names a language cagents writes, or none, is set
/// apart without its fence, and holds everything down to the last one.
#[test]
fn a_request_sets_its_fenced_block_apart() {
    for (description, block) in [
        ("Continue?\n\n```sh\nls -a\n```", "ls -a"),
        ("Continue?\n```diff\n-old\n+new\n```", "-old\n+new"),
        ("Continue?\n```text\nname: a\n```", "name: a"),
        ("Continue?\n``` SH \r\nls -a\n```", "ls -a"),
        ("Continue?\n```\nls -a\n```", "ls -a"),
        ("Continue?\n```sh\nls -a", "ls -a"),
        ("Continue?\n```sh\necho ```", "echo ```"),
        ("Continue?\n```text\n  a:\n    b\n```", "  a:\n    b"),
        ("Continue?\r\n```text\r\n\r\n  a\r\n```\r\n", "  a"),
        (
            "Continue?\n```sh\nls\n```\nThen:\n```production\nrm a\n```",
            "ls\n```\nThen:\n```production\nrm a",
        ),
    ] {
        let shown = request_texts(description);
        for part in ["Continue?", block] {
            assert!(
                shown.iter().any(|text| text == part),
                "{description:?}: {shown:?}"
            );
        }
    }
}

/// What comes with an authorization page is written out as a request is.
#[test]
fn an_authorization_page_spells_out_its_instructions() {
    let (mut runtime, handle) = frame_cost::live_runtime(&[]);
    publish_working(&mut runtime, &handle, |snapshot| {
        snapshot.open_url = Some((
            "https://example.com/authorize".into(),
            "Sign in\u{200b} to go on".into(),
        ));
    });
    let renderer = crate::app::tests::headless_renderer();
    let mut element = view_at(&runtime, 960.0);
    let (mut tree, node) = laid_out(&mut element, &renderer, iced::Size::new(960.0, 900.0));
    let shown = operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        TextsAndProse::default(),
    )
    .0;
    assert!(
        shown.iter().any(|text| text == "Sign in\\u{200b} to go on"),
        "{shown:?}"
    );
}

fn choice(id: &str) -> chat::Choice {
    chat::Choice {
        id: id.into(),
        label: id.into(),
        description: String::new(),
    }
}

/// The order the answers are drawn in is the order the keyboard reaches
/// them: the narrowest yes, the no beside it, and the widest grant last.
/// Enter gives none of them.
#[test]
fn the_no_stands_beside_the_narrowest_yes_and_enter_never_grants() {
    let permission = chat::Request {
        kind: crate::chat::RequestKind::Approval,
        id: "r1".into(),
        title: "Command approval".into(),
        description: String::new(),
        fields: Vec::new(),
        actions: vec![
            choice("acceptForSession"),
            choice("accept"),
            choice("decline"),
        ],
        subject: None,
    };
    let mut ordered = permission.actions.clone();
    ordered.sort_by_key(stake);
    assert_eq!(
        ordered
            .iter()
            .map(|choice| choice.id.as_str())
            .collect::<Vec<_>>(),
        vec!["accept", "decline", "acceptForSession"]
    );
    assert_eq!(
        submit_answer(&permission),
        None,
        "a question with something to refuse must not answer to Enter"
    );

    // Ordinary question forms can submit on Enter even when cancellation
    // is available. Their explicit semantic kind prevents granting permission.
    let questions = chat::Request {
        kind: chat::RequestKind::Question,
        fields: vec![chat::Field {
            id: "answer".into(),
            label: "Question".into(),
            description: String::new(),
            choices: vec![],
            multiple: false,
            secret: false,
            initial: String::new(),
            choices_only: false,
        }],
        actions: vec![choice("submit"), choice("cancel")],
        ..permission
    };
    assert_eq!(
        submit_answer(&questions).map(|choice| choice.id.as_str()),
        Some("submit")
    );
    assert_eq!(
        primary_answer(&questions).map(|choice| choice.id.as_str()),
        Some("submit")
    );
    assert_eq!(
        ordered_answers(&questions)
            .iter()
            .map(|choice| choice.id.as_str())
            .collect::<Vec<_>>(),
        vec!["submit", "cancel"]
    );
    let yes_no = chat::Request {
        fields: vec![],
        ..questions.clone()
    };
    assert!(
        submit_answer(&yes_no).is_none(),
        "fieldless confirmation requires an explicit click"
    );
    assert_eq!(
        primary_answer(&yes_no).map(|choice| choice.id.as_str()),
        Some("submit")
    );
    for kind in [chat::RequestKind::Approval, chat::RequestKind::Consent] {
        let explicit = chat::Request {
            kind,
            ..questions.clone()
        };
        assert!(submit_answer(&explicit).is_none());
        assert!(primary_answer(&explicit).is_none());
        assert_eq!(ordered_answers(&explicit)[0].id, "submit");
    }
    // Claude's transport retains allow/deny while the product is a question.
    let claude = chat::Request {
        actions: vec![choice("allow"), choice("deny")],
        ..questions
    };
    assert_eq!(
        primary_answer(&claude).map(|choice| choice.id.as_str()),
        Some("allow")
    );
    assert_eq!(
        submit_answer(&claude).map(|choice| choice.id.as_str()),
        Some("allow")
    );
    assert_eq!(ordered_answers(&claude)[0].id, "allow");
}

/// Codex names its decisions only by label. "Always allow" keeps a rule past
/// the chat, so it is drawn with the broad grants, never before allowing for
/// the chat as though it were allowing once.
#[test]
fn a_grant_that_is_remembered_is_the_broadest_answer() {
    let labelled = |id: &str, label: &str| chat::Choice {
        id: id.into(),
        label: label.into(),
        description: String::new(),
    };
    let codex = chat::Request {
        kind: chat::RequestKind::Approval,
        id: "codex".into(),
        title: "Command approval".into(),
        description: "Needs network\ncargo fetch\nWorking directory: /srv/app".into(),
        fields: vec![],
        actions: vec![
            labelled("decision-0", "Allow once"),
            labelled("decision-1", "Allow in this chat"),
            labelled("decision-2", "Always allow “cargo fetch”"),
            labelled("decision-3", "Deny"),
        ],
        subject: None,
    };
    assert_eq!(
        ordered_answers(&codex)
            .iter()
            .map(|choice| choice.id.as_str())
            .collect::<Vec<_>>(),
        ["decision-0", "decision-3", "decision-1", "decision-2"]
    );
}

/// What an answer remembers is named on its button, whatever words the name
/// holds, and written out beneath the answers, where a keyboard reaches it.
#[test]
fn what_an_approval_would_remember_is_named_and_written_out() {
    let answer = |id: &str, label: &str, terms: &str| chat::Choice {
        id: id.into(),
        label: label.into(),
        description: terms.into(),
    };
    let request = chat::Request {
        kind: chat::RequestKind::Approval,
        id: "codex".into(),
        title: "Command approval".into(),
        description: "npm run cancel-jobs".into(),
        fields: vec![],
        actions: vec![
            answer("decision-0", "Allow once", ""),
            answer(
                "decision-1",
                "Always allow “npm run cancel-jobs”",
                "Allows every command that starts with npm run cancel-jobs, in every chat.",
            ),
            answer(
                "decision-2",
                "Always allow “deny.example.com”",
                "Allows network access to deny.example.com, in every chat.",
            ),
            answer(
                "decision-3",
                "Always deny “every.example.com”",
                "Refuses network access to every.example.com, in every chat.",
            ),
            // One this version doesn't know is as broad as it may be.
            answer("decision-4", "Accept for folder", "path: /srv"),
        ],
        subject: None,
    };
    assert_eq!(
        ordered_answers(&request)
            .iter()
            .map(|choice| choice.id.as_str())
            .collect::<Vec<_>>(),
        [
            "decision-0",
            "decision-3",
            "decision-1",
            "decision-2",
            "decision-4"
        ]
    );
    let answers = Answers::new();
    let answer_context = AnswerContext::fixture(TerminalId::new());
    for surface in [
        RequestSurface::Transcript,
        RequestSurface::TranscriptOverSubagent,
    ] {
        let mut element = RequestCard {
            surface,
            ..RequestCard::new(
                Target {
                    card: CardId::new(),
                    generation: 1,
                },
                answer_context.clone(),
                &request,
                &answers,
            )
        }
        .view();
        let said = super::super::test_support::texts(&mut element, iced::Size::new(520.0, 1000.0));
        for choice in &request.actions[1..] {
            let terms = format!("{}: {}", choice.label, choice.description);
            assert!(said.contains(&terms), "{terms}: {said:?}");
        }
    }
}

/// A plan whose request doesn't say which answer keeps the permission setting
/// offers them all alike, in the provider's order, and no key gives one.
#[test]
fn a_plan_that_does_not_say_what_approving_does_recommends_nothing() {
    let plan = chat::Request {
        kind: chat::RequestKind::Plan,
        id: "plan".into(),
        title: "Claude proposed a plan".into(),
        description: "# Plan".into(),
        fields: vec![chat::Field {
            id: "feedback".into(),
            label: "What should change?".into(),
            description: String::new(),
            choices: vec![],
            multiple: false,
            secret: false,
            initial: String::new(),
            choices_only: false,
        }],
        actions: vec![
            choice("approve:acceptEdits"),
            choice("approve:manual"),
            choice("deny"),
        ],
        subject: None,
    };
    assert_eq!(
        ordered_answers(&plan)
            .iter()
            .map(|choice| choice.id.as_str())
            .collect::<Vec<_>>(),
        ["approve:acceptEdits", "approve:manual", "deny"]
    );
    assert_eq!(primary_answer(&plan), None);
    assert_eq!(submit_answer(&plan), None, "Enter never answers a plan");
}

/// While a request stands above the composer, the conversation says once that
/// it waits: on the row of the call that asks, in place of its spinner, or on
/// the closing line where no row can say it.
#[test]
fn a_conversation_that_waits_on_the_person_says_so_once() {
    use crate::sidebar::AttentionState;
    let call = |id: &str, name: &str, input: serde_json::Value, status| chat::Item {
        id: id.into(),
        role: chat::Role::Assistant,
        content: ItemContent::Tool {
            name: name.into(),
            input: input.to_string(),
            output: String::new(),
            status,
        },
        started_at: Some(1_000),
        at: None,
    };
    let fetch = |status| {
        call(
            "fetch",
            "WebFetch",
            serde_json::json!({ "url": "https://example.com" }),
            status,
        )
    };
    let waiting = |item: chat::Item, kind| {
        let prompt = chat::Item {
            id: "prompt".into(),
            role: chat::Role::User,
            content: ItemContent::Text {
                text: "Read the page".into(),
                thinking: false,
                phase: chat::Phase::Final,
            },
            started_at: Some(1_000),
            at: Some(1_000),
        };
        let (mut runtime, handle) = frame_cost::live_runtime(&[prompt, item]);
        let snapshot = Arc::make_mut(&mut runtime.snapshot);
        snapshot.busy = true;
        snapshot.requests = vec![chat::Request {
            kind,
            id: "asked".into(),
            title: "Allow it?".into(),
            description: String::new(),
            fields: vec![],
            actions: vec![choice("allow"), choice("deny")],
            subject: None,
        }];
        runtime.turns = turn::group(
            &runtime.snapshot.items,
            &runtime.asked_after,
            crate::app::chat_ui::Presentations(&runtime.cache),
        )
        .into();
        (runtime, handle)
    };
    let closing = |runtime: &Runtime| {
        let (glyph, label) = runtime
            .timeline_activity(false, None)
            .expect("the agent waits");
        runtime.closing_line(glyph, label, false, None)
    };

    // The call it asks for says what it waits on, and nothing repeats it.
    let (mut runtime, _handle) = waiting(
        fetch(chat::ToolStatus::Running),
        chat::RequestKind::Approval,
    );
    assert_eq!(
        runtime.strip_status(&runtime.turns[0]),
        Some(disclosure::Status::Waiting(AttentionState::Approval))
    );
    assert_eq!(closing(&runtime), None);
    // What subagents do meanwhile is said nowhere else.
    Arc::make_mut(&mut runtime.snapshot).subagents = vec![native_child_fixture()];
    assert_eq!(
        closing(&runtime),
        Some((TurnStateGlyph::WorkingDot, "1 subagent working".to_owned()))
    );
    // Answered, the call runs.
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.subagents.clear();
    snapshot.requests.clear();
    assert_eq!(
        runtime.strip_status(&runtime.turns[0]),
        Some(chat::ToolStatus::Running.into())
    );

    // No row runs, so the closing line is the one to say it.
    let (runtime, _handle) = waiting(
        fetch(chat::ToolStatus::Succeeded),
        chat::RequestKind::Approval,
    );
    let said = |state: AttentionState| {
        Some((
            TurnStateGlyph::Icon(state.glyph().expect("a glyph")),
            state.look().label.to_owned(),
        ))
    };
    assert_eq!(closing(&runtime), said(AttentionState::Approval));

    // A plan's own row says it waits to be read. A row for an agent at work
    // says only that, so what that agent asks for is said below it.
    let plan = || {
        call(
            "plan",
            "ExitPlanMode",
            serde_json::json!({ "plan": "# Read the page" }),
            chat::ToolStatus::Running,
        )
    };
    let (runtime, _handle) = waiting(plan(), chat::RequestKind::Plan);
    assert_eq!(closing(&runtime), None);
    let (runtime, _handle) = waiting(plan(), chat::RequestKind::Approval);
    assert_eq!(closing(&runtime), said(AttentionState::Approval));
    let (runtime, _handle) = waiting(
        call(
            "agent",
            "Agent",
            serde_json::json!({
                "subagent_type": "reviewer",
                "description": "Read the page",
                "prompt": "Read the page"
            }),
            chat::ToolStatus::Running,
        ),
        chat::RequestKind::Approval,
    );
    assert_eq!(closing(&runtime), said(AttentionState::Approval));
}

/// With several steps running, the one the agent asks about says it waits,
/// with its group, wherever it stands among them. The others run on, and
/// where the step can't be told none is named.
#[test]
fn the_step_an_approval_is_about_waits_among_those_that_run() {
    use crate::sidebar::AttentionState;
    let command = |id: &str| chat::Item {
        id: id.into(),
        role: chat::Role::Assistant,
        content: ItemContent::Command {
            label: String::new(),
            command: format!("make {id}"),
            working_directory: "/project".into(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Running,
            exit_code: None,
            duration_ms: None,
            output: String::new(),
        },
        started_at: Some(1_000),
        at: Some(1_000),
    };
    let asks = |agent: &str, literal: &str| chat::Request {
        kind: chat::RequestKind::Approval,
        id: "asked".into(),
        title: "Allow it?".into(),
        description: String::new(),
        fields: vec![],
        actions: vec![choice("allow"), choice("deny")],
        subject: Some(Box::new(chat::Subject {
            heading: format!("{agent} wants to run a command"),
            literal: literal.into(),
            ..chat::Subject::default()
        })),
    };
    let (mut runtime, handle) = frame_cost::live_runtime(&[
        message("prompt", chat::Role::User, "Build it.", false, 0),
        command("build"),
        command("test"),
    ]);
    let waits = Some(disclosure::Status::Waiting(AttentionState::Approval));
    let marks = |runtime: &Runtime| {
        ["build", "test"].map(|id| {
            let item = runtime
                .snapshot
                .items
                .iter()
                .find(|item| item.id == id)
                .unwrap();
            runtime.step_mark(item)
        })
    };
    publish_working(&mut runtime, &handle, |_| {});
    assert_eq!(marks(&runtime), [None, None]);
    let before = row_fingerprints(&runtime, 0);

    publish_working(&mut runtime, &handle, |snapshot| {
        snapshot.requests = vec![asks("Claude", "make build")];
    });
    assert_eq!(marks(&runtime), [waits, None]);
    // The request's card says all that the step would, so only what else runs
    // is in the group.
    assert_eq!(
        runtime.strip_status(&runtime.turns[0]),
        Some(disclosure::Status::Tool(chat::ToolStatus::Running))
    );
    let (glyph, label) = runtime
        .timeline_activity(false, None)
        .expect("the agent waits");
    assert_eq!(runtime.closing_line(glyph, label, false, None), None);
    assert_ne!(
        row_fingerprints(&runtime, 0),
        before,
        "the group is drawn again"
    );

    // A command that isn't shown, and one a subagent asks to run.
    for request in [
        asks("Claude", "rm -r build"),
        asks("A Claude subagent", "make build"),
    ] {
        publish_working(&mut runtime, &handle, |snapshot| {
            snapshot.requests = vec![request.clone()];
            snapshot.subagents = vec![native_child_fixture()];
        });
        assert_eq!(marks(&runtime), [None, None]);
        assert_ne!(runtime.strip_status(&runtime.turns[0]), waits);
        let (glyph, label) = runtime
            .timeline_activity(false, None)
            .expect("the agent waits");
        let (_, said) = runtime
            .closing_line(glyph, label, false, None)
            .expect("the closing line says it");
        assert!(
            said.starts_with(AttentionState::Approval.look().label),
            "{said}"
        );
    }
}

/// What is decided takes a share of the pane, so a tall pane shows more of it
/// and a short one keeps the answers in reach, and the conversation says it
/// waits on a plan rather than a permission.
#[test]
fn a_plan_takes_a_share_of_the_pane_and_is_named_as_what_waits() {
    let (short, tall) = (request_ceiling(400.0), request_ceiling(1360.0));
    assert!(tall > short, "{short} {tall}");
    assert!(tall < 1360.0 * 0.75, "the chat keeps some of it");
    assert!(short >= 320.0, "{short}");
    assert!(request_ceiling(f32::INFINITY).is_finite());

    let (mut runtime, _handle) = furnished_runtime();
    let plan = chat::Request {
        kind: chat::RequestKind::Plan,
        id: "plan".into(),
        title: "Claude proposed a plan".into(),
        description: "# Plan".into(),
        fields: vec![],
        actions: vec![choice("approve:acceptEdits"), choice("deny")],
        subject: None,
    };
    Arc::make_mut(&mut runtime.snapshot).requests = vec![plan.clone()];
    assert_eq!(
        runtime.conversation_status_base(false).1,
        "Waiting for you to review a plan"
    );
    let permission = chat::Request {
        kind: chat::RequestKind::Approval,
        id: "bash".into(),
        ..plan.clone()
    };
    Arc::make_mut(&mut runtime.snapshot).requests = vec![plan, permission];
    assert_eq!(
        runtime.conversation_status_base(false).1,
        "Waiting for your permission",
        "a permission alongside it is the one to name"
    );
}

fn model(id: &str, label: &str) -> chat::Model {
    chat::Model {
        id: id.into(),
        label: label.into(),
        reasoning: Vec::new(),
    }
}

fn listed<'a>(groups: &[(Provider, Vec<ModelRow<'a>>)]) -> Vec<(Provider, Vec<&'a str>)> {
    groups
        .iter()
        .map(|(provider, rows)| {
            (
                *provider,
                rows.iter()
                    .map(|row| row.model.map_or("default", |model| model.id.as_str()))
                    .collect(),
            )
        })
        .collect()
}

/// A draft can start on a provider's default model as well as a named
/// one, so the default heads each provider's group; a started
/// conversation can only switch to a model it names.
#[test]
fn model_search_matches_the_visible_default_alias_label() {
    let models = [model("default", "Opus 5.5")];
    assert_eq!(model_hits(&models, "Default (Opus")[0].id, "default");
    let offers = [Offer {
        provider: Provider::Claude,
        models: &models,
        catalog: None,
    }];
    assert_eq!(
        listed(&model_rows(&offers, "", true)),
        [(Provider::Claude, vec!["default"])]
    );
}

/// What the open model picker of `runtime` offers, each with what is said of it.
fn model_picker_choices(runtime: &Runtime) -> Vec<(String, Option<String>)> {
    use iced::advanced::Layout;
    let renderer = crate::app::tests::headless_renderer();
    let mut menu = runtime.model_search(Vec::new(), None).unwrap();
    let (tree, node) = laid_out(&mut menu, &renderer, iced::Size::new(900.0, 900.0));
    let accessible =
        menu.as_widget()
            .a11y_nodes(Layout::new(&node), &tree, iced::mouse::Cursor::Unavailable);
    a11y_nodes(&accessible)
        .filter_map(|node| {
            node.node().label().map(|name| {
                (
                    name.to_owned(),
                    node.node().description().map(str::to_owned),
                )
            })
        })
        .collect()
}

#[test]
fn footer_cached_implicit_default_mounts_checked_model_and_effort_choices() {
    let (mut runtime, _handle) = furnished_runtime();
    runtime.model_picker = Some(ModelPicker::default());
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.models = vec![chat::Model {
        id: "default".into(),
        label: "Default (Opus 5.5)".into(),
        reasoning: vec!["low".into(), "high".into()],
    }];
    snapshot.selected_model = None;
    snapshot.reasoning = None;
    snapshot.active_model = None;
    let choices = model_picker_choices(&runtime);
    for title in ["Default (Opus 5.5)", "Default", "Low", "High"] {
        assert!(
            choices.iter().any(|(name, selected)| name == title
                && selected.as_deref() == title.starts_with("Default").then_some("Selected")),
            "{choices:?}"
        );
    }

    // Nothing has told which model a chat that was never reached has, and an
    // effort would be set along with that.
    runtime.connection = Connection::Connecting;
    runtime.disconnected = true;
    runtime.session.launch.session_id = Some("fixture-thread".into());
    assert!(runtime.model_unheard());
    let choices = model_picker_choices(&runtime);
    let named = |title| choices.iter().any(|(name, _)| name == title);
    assert!(named("Default (Opus 5.5)") && !named("Low"), "{choices:?}");
    assert!(
        choices
            .iter()
            .all(|(_, selected)| selected.as_deref() != Some("Selected")),
        "{choices:?}"
    );
}

#[test]
fn footer_effort_labels_and_default_row_use_person_facing_names() {
    let model = chat::Model {
        id: "model".into(),
        label: "Model".into(),
        reasoning: ["low", "medium", "high", "xhigh", "max"]
            .map(str::to_owned)
            .into(),
    };
    assert_eq!(
        reasoning_rows(&model, None),
        vec![
            (None, "Default".into()),
            (Some("low"), "Low".into()),
            (Some("medium"), "Medium".into()),
            (Some("high"), "High".into()),
            (Some("xhigh"), "Extra high".into()),
            (Some("max"), "Max".into()),
        ]
    );
    assert_eq!(
        reasoning_rows(&model, Some("medium"))[0],
        (None, "Default (Medium)".into())
    );
    assert_eq!(effort_label("ultra"), "Ultra");
    assert_eq!(effort_label("future-effort"), "Future effort");
    for worded in ["Budget 3", "32k-budget", "Extended (32k_budget)", ""] {
        assert_eq!(effort_label(worded), worded);
    }
}

#[test]
fn resolve_model_label_names_acp_combined_and_concrete_claude_ids() {
    let agy_models = vec![
        chat::Model {
            id: "gemini-4-neon".into(),
            label: "Gemini 4 Neon".into(),
            reasoning: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
        },
        chat::Model {
            id: "gpt-oss-120b-medium".into(),
            label: "GPT-OSS 120B (Medium)".into(),
            reasoning: Vec::new(),
        },
    ];
    assert_eq!(
        resolve_model_label(
            Provider::Antigravity,
            "gemini-4-neon-xhigh",
            [agy_models.as_slice()],
        ),
        "Gemini 4 Neon · Extra high"
    );
    assert_eq!(
        resolve_model_label(
            Provider::Antigravity,
            "gpt-oss-120b-medium",
            [agy_models.as_slice()],
        ),
        "GPT-OSS 120B (Medium)"
    );
    assert_eq!(
        resolve_model_label(
            Provider::Antigravity,
            "unknown-future-model",
            [agy_models.as_slice()],
        ),
        "unknown-future-model"
    );

    let claude_models = vec![
        chat::Model {
            id: "haiku".into(),
            label: "Haiku 4.5".into(),
            reasoning: Vec::new(),
        },
        chat::Model {
            id: "opus".into(),
            label: "Opus 4.6".into(),
            reasoning: Vec::new(),
        },
    ];
    assert_eq!(
        resolve_model_label(
            Provider::Claude,
            "claude-haiku-4-5-20251001",
            [claude_models.as_slice()],
        ),
        "Haiku 4.5"
    );
    assert_eq!(
        resolve_model_label(Provider::Claude, "opus[1m]", [claude_models.as_slice()]),
        "Opus 4.6"
    );

    // Non-ACP providers never embed reasoning effort in model IDs, so an
    // unknown ID ending in an effort word is kept verbatim rather than split.
    let codex_models = vec![chat::Model {
        id: "gpt-5.1-codex".into(),
        label: "GPT-5.1 Codex".into(),
        reasoning: vec!["low".into(), "medium".into(), "high".into(), "max".into()],
    }];
    assert_eq!(
        resolve_model_label(
            Provider::Codex,
            "gpt-5.1-codex-max",
            [codex_models.as_slice()],
        ),
        "gpt-5.1-codex-max"
    );
}

#[test]
fn footer_staged_choice_tooltip_keeps_running_values_separate() {
    let (mut runtime, _handle) = furnished_runtime();
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.models = vec![
        model("default", "Default (Opus 5.5)"),
        model("next", "Next model"),
    ];
    snapshot.selected_model = Some("default".into());
    snapshot.reasoning = None;
    snapshot.active_model = Some(chat::ActiveModel {
        aliases: vec!["default".into(), "opus".into()],
        id: "claude-opus-5-5".into(),
        label: "Opus 5.5".into(),
        reasoning: None,
        default_reasoning: Some("medium".into()),
    });
    assert_eq!(
        staged_model_choice(snapshot, ChosenModel::reported(snapshot)),
        None
    );
    snapshot.models.push(model("opus", "Opus 5.5"));
    snapshot.selected_model = Some("opus".into());
    assert_eq!(
        staged_model_choice(snapshot, ChosenModel::reported(snapshot)),
        None,
        "ordinary aliases also resolve to the running model"
    );
    snapshot.selected_model = None;
    assert_eq!(
        staged_model_choice(snapshot, ChosenModel::reported(snapshot)),
        None
    );
    snapshot.models[0].label = "Default (Another model)".into();
    snapshot
        .active_model
        .as_mut()
        .unwrap()
        .aliases
        .retain(|alias| alias != "default");
    assert_eq!(
        staged_model_choice(snapshot, ChosenModel::reported(snapshot)).as_deref(),
        Some("Default (Another model)")
    );
    snapshot.models[0].label = "Default (Opus 5.5)".into();
    snapshot
        .active_model
        .as_mut()
        .unwrap()
        .aliases
        .push("default".into());
    snapshot.selected_model = Some("default".into());
    snapshot.reasoning = Some("high".into());
    assert_eq!(
        staged_model_choice(snapshot, ChosenModel::reported(snapshot)).as_deref(),
        Some("High effort")
    );
    assert_eq!(
        footer_model_label(
            snapshot,
            ChosenModel::reported(snapshot),
            false,
            Provider::Claude,
            FooterFit::Wide,
            None,
            None
        ),
        "Opus 5.5"
    );
    snapshot.active_model.as_mut().unwrap().reasoning = Some("high".into());
    assert_eq!(
        staged_model_choice(snapshot, ChosenModel::reported(snapshot)),
        None
    );
    snapshot.reasoning = None;
    assert_eq!(
        staged_model_choice(snapshot, ChosenModel::reported(snapshot)).as_deref(),
        Some("Default effort")
    );
    snapshot.selected_model = Some("next".into());
    assert_eq!(
        staged_model_choice(snapshot, ChosenModel::reported(snapshot)).as_deref(),
        Some("Next model · Default effort")
    );
    let catalog = crate::account::cache::Catalog {
        models: snapshot.models.clone(),
        observed_at: 1,
        default_model: None,
        reasoning_defaults: [("next".into(), "high".into())].into(),
        effort_descriptions: Default::default(),
    };
    assert_eq!(
        reasoning_default(snapshot, &snapshot.models[1], Some(&catalog)),
        Some("high")
    );
    assert_eq!(reasoning_default(snapshot, &snapshot.models[1], None), None);
    snapshot.models[1].label = "Opus 5.5".into();
    assert_eq!(
        staged_model_choice(snapshot, ChosenModel::reported(snapshot)).as_deref(),
        Some("Opus 5.5 · Default effort"),
        "distinct concrete models can share a display name"
    );
    assert_eq!(
        reasoning_default(snapshot, &snapshot.models[1], Some(&catalog)),
        Some("high")
    );
    snapshot.active_model = None;
    assert_eq!(
        staged_model_choice(snapshot, ChosenModel::reported(snapshot)),
        None
    );
    snapshot.selected_model = Some("default".into());
    assert_eq!(
        footer_model_label(
            snapshot,
            ChosenModel::reported(snapshot),
            false,
            Provider::Claude,
            FooterFit::Wide,
            None,
            None
        ),
        "Default (Opus 5.5)"
    );
    snapshot.reasoning = Some("high".into());
    for provider in [Provider::Claude, Provider::Codex] {
        assert_eq!(
            footer_model_label(
                snapshot,
                ChosenModel::reported(snapshot),
                false,
                provider,
                FooterFit::Wide,
                None,
                None
            ),
            "Default (Opus 5.5) · High"
        );
    }
}

#[test]
fn footer_staged_model_uses_reported_aliases_even_when_their_names_differ() {
    let (mut runtime, _handle) = furnished_runtime();
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.models = vec![
        model("opusplan", "Opus Plan"),
        model("deployment-current", "Team model"),
    ];
    snapshot.reasoning = None;
    snapshot.active_model = Some(chat::ActiveModel {
        id: "claude-sonnet-5-5".into(),
        label: "Sonnet 5.5".into(),
        aliases: vec!["deployment-current".into(), "opusplan".into()],
        reasoning: None,
        default_reasoning: None,
    });
    for alias in ["opusplan", "deployment-current"] {
        snapshot.selected_model = Some(alias.into());
        assert_eq!(
            staged_model_choice(snapshot, ChosenModel::reported(snapshot)),
            None
        );
    }
    snapshot.active_model.as_mut().unwrap().aliases.clear();
    assert_eq!(
        staged_model_choice(snapshot, ChosenModel::reported(snapshot)).as_deref(),
        Some("Team model"),
        "an unreported alias resolution cannot be inferred from its display name"
    );
}

#[test]
fn footer_model_label_names_active_model_and_keeps_draft_alias() {
    let (mut runtime, _handle) = furnished_runtime();
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.models = vec![model("default", "Default (Opus 5.5)")];
    snapshot.selected_model = Some("default".into());
    snapshot.reasoning = None;
    snapshot.active_model = Some(chat::ActiveModel {
        aliases: Vec::new(),
        id: "claude-opus-5-5".into(),
        label: "Opus 5.5".into(),
        reasoning: None,
        default_reasoning: None,
    });
    for fit in [FooterFit::Wide, FooterFit::Narrow, FooterFit::Tight] {
        assert_eq!(
            footer_model_label(
                snapshot,
                ChosenModel::reported(snapshot),
                false,
                Provider::Claude,
                fit,
                None,
                None
            ),
            "Opus 5.5"
        );
        assert_eq!(
            footer_model_label(
                snapshot,
                ChosenModel::reported(snapshot),
                true,
                Provider::Claude,
                fit,
                None,
                None
            ),
            "Default (Opus 5.5)"
        );
    }
    snapshot.selected_model = None;
    assert_eq!(
        footer_model_label(
            snapshot,
            ChosenModel::reported(snapshot),
            true,
            Provider::Claude,
            FooterFit::Wide,
            None,
            None
        ),
        "Default (Opus 5.5)"
    );
    snapshot.selected_model = Some("next-turn-model".into());
    assert_eq!(
        footer_model_label(
            snapshot,
            ChosenModel::reported(snapshot),
            false,
            Provider::Claude,
            FooterFit::Wide,
            None,
            None
        ),
        "Opus 5.5"
    );
    snapshot.active_model = None;
    assert_eq!(
        footer_model_label(
            snapshot,
            ChosenModel::reported(snapshot),
            false,
            Provider::Claude,
            FooterFit::Wide,
            None,
            None
        ),
        "next-turn-model"
    );
    assert_eq!(
        footer_model_label(
            snapshot,
            ChosenModel::reported(snapshot),
            true,
            Provider::Claude,
            FooterFit::Wide,
            None,
            None
        ),
        "next-turn-model"
    );
}

#[test]
fn draft_default_effort_stays_hidden_while_attachment_choice_is_pending() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let models = vec![chat::Model {
        id: "offline-mini".into(),
        label: "Offline Mini".into(),
        reasoning: vec!["medium".into(), "high".into()],
    }];
    let active = chat::ActiveModel {
        aliases: Vec::new(),
        id: "offline-mini".into(),
        label: "Offline Mini".into(),
        reasoning: None,
        default_reasoning: Some("medium".into()),
    };
    drop(app.observe_listed_models(Provider::Codex, models.clone(), Some(&active)));
    let card = super::super::tests::draft_chat_for_provider(&mut app, Provider::Codex);
    let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) else {
        panic!("draft");
    };
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.models = models;
    snapshot.selected_model = Some("offline-mini".into());
    snapshot.reasoning = Some("medium".into());
    let _chooser = runtime.begin_attachment_choice().unwrap();
    assert!(runtime.is_draft());
    assert!(!runtime.choosing());
    let texts = texts(&mut app.chat_view(card), iced::Size::new(900.0, 900.0));
    assert!(
        texts.iter().any(|text| text == "Offline Mini"),
        "{:?}",
        texts
    );
    assert!(
        !texts.iter().any(|text| text.contains("Medium")),
        "{:?}",
        texts
    );
}

#[test]
fn draft_footer_suppresses_catalog_default_but_keeps_high_override() {
    let (mut runtime, _handle) = furnished_runtime();
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.models = vec![model("offline-mini", "Offline Mini")];
    snapshot.selected_model = Some("offline-mini".into());
    snapshot.reasoning = Some("medium".into());
    let catalog = crate::account::cache::Catalog {
        models: snapshot.models.clone(),
        observed_at: 1,
        default_model: Some("offline-mini".into()),
        reasoning_defaults: [("offline-mini".into(), "medium".into())].into(),
        effort_descriptions: Default::default(),
    };
    assert_eq!(
        footer_model_label(
            snapshot,
            ChosenModel::reported(snapshot),
            true,
            Provider::Codex,
            FooterFit::Wide,
            None,
            catalog.default_effort(snapshot.selected_model.as_deref())
        ),
        "Offline Mini"
    );
    assert_eq!(
        footer_model_label(
            snapshot,
            ChosenModel::reported(snapshot),
            true,
            Provider::Codex,
            FooterFit::Wide,
            None,
            None
        ),
        "Offline Mini · Medium",
        "an unknown default does not erase the explicit choice"
    );
    snapshot.selected_model = None;
    assert_eq!(
        footer_model_label(
            snapshot,
            ChosenModel::reported(snapshot),
            true,
            Provider::Codex,
            FooterFit::Wide,
            advertised_default(&snapshot.models, Some(&catalog)),
            catalog.default_effort(None)
        ),
        "Default (Offline Mini)",
        "the default reads as the model it resolves to, as Claude's does"
    );
    for (fit, unknown) in [
        (FooterFit::Wide, "Codex · Default model"),
        (FooterFit::Narrow, "Default model"),
    ] {
        assert_eq!(
            footer_model_label(
                snapshot,
                ChosenModel::reported(snapshot),
                true,
                Provider::Codex,
                fit,
                None,
                catalog.default_effort(None)
            ),
            unknown,
            "a default the provider has not named still says whose it is"
        );
    }
    snapshot.selected_model = Some("offline-mini".into());
    snapshot.reasoning = Some("high".into());
    assert_eq!(
        footer_model_label(
            snapshot,
            ChosenModel::reported(snapshot),
            true,
            Provider::Codex,
            FooterFit::Wide,
            None,
            catalog.default_effort(snapshot.selected_model.as_deref())
        ),
        "Offline Mini · High"
    );
}

#[test]
fn footer_model_label_appends_only_nondefault_effort_for_both_providers() {
    let (mut runtime, _handle) = furnished_runtime();
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.active_model = Some(chat::ActiveModel {
        aliases: Vec::new(),
        id: "resolved".into(),
        label: "Resolved model".into(),
        reasoning: None,
        default_reasoning: Some("medium".into()),
    });
    // A pending selection must not change what the running turn displays.
    snapshot.reasoning = Some("low".into());
    for provider in [Provider::Claude, Provider::Codex] {
        snapshot.active_model.as_mut().unwrap().reasoning = None;
        assert_eq!(
            footer_model_label(
                snapshot,
                ChosenModel::reported(snapshot),
                false,
                provider,
                FooterFit::Wide,
                None,
                None
            ),
            "Resolved model"
        );
        snapshot.active_model.as_mut().unwrap().reasoning = Some("medium".into());
        assert_eq!(
            footer_model_label(
                snapshot,
                ChosenModel::reported(snapshot),
                false,
                provider,
                FooterFit::Wide,
                None,
                None
            ),
            "Resolved model"
        );
        snapshot.active_model.as_mut().unwrap().reasoning = Some("high".into());
        assert_eq!(
            footer_model_label(
                snapshot,
                ChosenModel::reported(snapshot),
                false,
                provider,
                FooterFit::Wide,
                None,
                None
            ),
            "Resolved model · High"
        );
    }
}

#[test]
fn a_draft_offers_each_providers_default_ahead_of_its_models() {
    let model = |id: &str| chat::Model {
        id: id.into(),
        label: id.into(),
        reasoning: Vec::new(),
    };
    let codex = [model("gpt-a"), model("gpt-b")];
    let offers = [
        Offer {
            provider: Provider::Codex,
            models: &codex,
            catalog: None,
        },
        Offer {
            provider: Provider::Claude,
            models: &[],
            catalog: None,
        },
    ];
    assert_eq!(
        listed(&model_rows(&offers, "", true)),
        [
            (Provider::Codex, vec!["default", "gpt-a", "gpt-b"]),
            (Provider::Claude, vec!["default"]),
        ]
    );
    assert_eq!(
        listed(&model_rows(&offers[..1], "", false)),
        [(Provider::Codex, vec!["gpt-a", "gpt-b"])]
    );
    assert_eq!(
        listed(&model_rows(&offers, "gpt-b", true)),
        [(Provider::Codex, vec!["gpt-b"])]
    );
}

/// Oh My Pi lists Anthropic's models by alias and by date, under one name.
#[test]
fn a_model_listed_under_two_ids_is_one_row_and_the_one_in_use_stays() {
    let models = [
        model("anthropic/claude-opus-4-5", "Claude Opus 4.5"),
        model("anthropic/claude-opus-4-5-20251101", "Claude Opus 4.5"),
        model("anthropic/claude-opus-5-5", "Claude Opus 5.5"),
    ];
    let offers = [Offer {
        provider: Provider::Omp,
        models: &models,
        catalog: None,
    }];
    let renderer = crate::app::tests::headless_renderer();
    for (current, query) in [
        (None, ""),
        (Some("anthropic/claude-opus-4-5-20251101"), ""),
        (None, "opus 4.5"),
        // Typed out, the dated one is found.
        (None, "20251101"),
    ] {
        let (mut list, _) = model_list(
            Target {
                card: CardId::new(),
                generation: 1,
            },
            &offers,
            false,
            (Provider::Omp, current),
            query,
            Provider::Omp,
        );
        let (mut tree, node) = laid_out(&mut list, &renderer, iced::Size::new(900.0, 4000.0));
        let texts = operated(&mut list, &mut tree, &node, &renderer, Texts(Vec::new()));
        assert_eq!(
            texts
                .0
                .iter()
                .filter(|text| *text == "Claude Opus 4.5")
                .count(),
            1,
            "{current:?} {query:?}: {:?}",
            texts.0
        );
        // Under its own ID where it is the dated one.
        assert_eq!(
            texts.0.iter().any(|text| text.contains("20251101")),
            current.is_some() || query == "20251101",
            "{current:?} {query:?}: {:?}",
            texts.0
        );
    }
}

/// Every provider's default reads one way: "Default" and the model it
/// resolves to, whether the provider lists the default as an alias, as
/// Claude does, or marks one of its models, as Codex, ACP agents and Muse
/// do. Where it hasn't said, the row says what the default is instead.
#[test]
fn every_providers_default_names_the_model_it_resolves_to() {
    let catalog = |models: &[chat::Model], default: Option<&str>| crate::account::cache::Catalog {
        models: models.to_vec(),
        observed_at: 1,
        default_model: default.map(str::to_owned),
        reasoning_defaults: Default::default(),
        effort_descriptions: Default::default(),
    };
    let codex = [model("gpt-5.4", "GPT-5.4"), model("gpt-5.5", "GPT-5.5")];
    let codex_catalog = catalog(&codex, Some("gpt-5.5"));
    let claude = [
        model("default", "Default (Opus 5.5)"),
        model("opus", "Opus 5.5"),
    ];
    let gemini = [model("gemini-4-neon", "Gemini 4 Neon")];
    let gemini_catalog = catalog(&gemini, Some("gemini-4-neon"));
    let omp = [model("kimi", "Kimi")];
    // A default naming a model the provider no longer lists is unknown.
    let omp_catalog = catalog(&omp, Some("retired"));
    let offers = [
        Offer {
            provider: Provider::Codex,
            models: &codex,
            catalog: Some(&codex_catalog),
        },
        Offer {
            provider: Provider::Claude,
            models: &claude,
            catalog: None,
        },
        Offer {
            provider: Provider::Antigravity,
            models: &gemini,
            catalog: Some(&gemini_catalog),
        },
        Offer {
            provider: Provider::Omp,
            models: &omp,
            catalog: Some(&omp_catalog),
        },
        Offer {
            provider: Provider::Muse,
            models: &[],
            catalog: None,
        },
    ];
    let renderer = crate::app::tests::headless_renderer();
    // Each provider's models are listed as the toolbar over them shows them,
    // one provider at a time; the toolbar names the provider.
    let texts_for = |browsing: Provider| {
        let (mut list, _) = model_list(
            Target {
                card: CardId::new(),
                generation: 1,
            },
            &offers,
            true,
            (Provider::Codex, None),
            "",
            browsing,
        );
        let (mut tree, node) = laid_out(&mut list, &renderer, iced::Size::new(900.0, 4000.0));
        let texts = operated(&mut list, &mut tree, &node, &renderer, Texts(Vec::new()));
        texts.0
    };
    let texts: Vec<Vec<String>> = offers
        .iter()
        .map(|offer| texts_for(offer.provider))
        .collect();
    let first = |provider: Provider| {
        let at = offers
            .iter()
            .position(|offer| offer.provider == provider)
            .unwrap();
        texts[at].iter().take(2).cloned().collect::<Vec<_>>()
    };
    assert_eq!(first(Provider::Codex), ["GPT-5.5", "Default"], "{texts:?}");
    assert_eq!(
        first(Provider::Claude),
        ["Opus 5.5", "Default"],
        "{texts:?}"
    );
    assert_eq!(
        first(Provider::Antigravity),
        ["Gemini 4 Neon", "Default"],
        "{texts:?}"
    );
    assert_eq!(
        first(Provider::Omp),
        ["Default model", "Whichever its settings choose"],
        "{texts:?}"
    );
    assert_eq!(
        first(Provider::Muse),
        ["Default model", "Its models are listed once it has run"],
        "{texts:?}"
    );
    assert!(
        !texts
            .iter()
            .flatten()
            .any(|text| text.contains("would choose itself")),
        "{texts:?}"
    );
    // The default is found by the model it resolves to, as Claude's
    // `default` alias is found by its label, but after the model the search
    // names, so Enter takes that model rather than whatever the provider's
    // setting next makes its default.
    assert_eq!(
        listed(&model_rows(&offers[..1], "5.5", true)),
        [(Provider::Codex, vec!["gpt-5.5", "default"])]
    );
    assert_eq!(
        listed(&model_rows(&offers[1..2], "opus", true)),
        [(Provider::Claude, vec!["opus", "default"])]
    );
    // A search for the default itself, or for the provider, still heads
    // with it.
    assert_eq!(
        listed(&model_rows(&offers[..1], "def", true)),
        [(Provider::Codex, vec!["default"])]
    );
    assert_eq!(
        listed(&model_rows(&offers[..1], "chatgpt", true)),
        [(Provider::Codex, vec!["default", "gpt-5.4", "gpt-5.5"])]
    );
    assert_eq!(
        listed(&model_rows(&offers[..1], "5.4", true)),
        [(Provider::Codex, vec!["gpt-5.4"])]
    );
}

#[test]
fn a_default_label_names_what_it_resolves_to_once() {
    assert_eq!(
        default_choice_label(Some("GPT-5.5"), "Default model"),
        "Default (GPT-5.5)"
    );
    assert_eq!(
        default_choice_label(Some("Default (recommended)"), "Default model"),
        "Default (recommended)"
    );
    assert_eq!(default_choice_label(None, "Default model"), "Default model");
    assert_eq!(
        model_choice_label(&model("default", "Opus 5.5")),
        "Default (Opus 5.5)"
    );
    assert_eq!(
        model_choice_label(&model("default", "Default (Opus 5.5)")),
        "Default (Opus 5.5)"
    );
}

/// A provider is named by the start of a word it is known by, not by
/// any letters its heading happens to contain, and not by one letter.
#[test]
fn a_search_names_a_provider_by_the_start_of_its_names() {
    let omp = [chat::Model {
        id: "kimi".into(),
        label: "Kimi".into(),
        reasoning: Vec::new(),
    }];
    let offers = [Offer {
        provider: Provider::Omp,
        models: &omp,
        catalog: None,
    }];
    for query in ["omp", "Other", "mod"] {
        assert_eq!(
            listed(&model_rows(&offers, query, true)),
            [(Provider::Omp, vec!["default", "kimi"])],
            "{query}"
        );
    }
    for query in ["the", "o", "er"] {
        assert!(model_rows(&offers, query, true).is_empty(), "{query}");
    }
    assert!(names_provider(Provider::Codex, "codex"));
    assert!(names_provider(Provider::Codex, "chat"));
    assert!(!names_provider(Provider::Claude, "laude"));
}

#[test]
fn clicking_a_model_keeps_the_popup_alive_until_selection() {
    use cosmic::iced::advanced::{
        Layout, Shell, clipboard, layout, mouse, renderer::Headless, widget::Tree,
    };
    use cosmic::iced::{Event, Point, Rectangle, Size};
    let renderer = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(<cosmic::Renderer as Headless>::new(
            iced::Font::DEFAULT,
            iced::Pixels(13.),
            Some("tiny-skia"),
        ))
        .unwrap();
    let target = Target {
        card: CardId::new(),
        generation: 1,
    };
    let models = vec![model("gpt-selected", "ChatGPT selected")];
    let offers = [Offer {
        provider: Provider::Codex,
        models: &models,
        catalog: None,
    }];
    let (mut element, _) = model_list(
        target,
        &offers,
        false,
        (Provider::Codex, None),
        "",
        Provider::Codex,
    );
    let mut tree = Tree::new(element.as_widget());
    let viewport = Rectangle::new(Point::ORIGIN, Size::new(300., 400.));
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, viewport.size()),
    );
    let field = Layout::new(&node)
        .children()
        .next()
        .unwrap()
        .bounds()
        .center();
    let row = Layout::new(&node)
        .children()
        .nth(1)
        .unwrap()
        .bounds()
        .center();
    let mut update = |pressed: bool, point: Point| {
        let mut messages = Vec::new();
        let event = Event::Mouse(if pressed {
            mouse::Event::ButtonPressed(mouse::Button::Left)
        } else {
            mouse::Event::ButtonReleased(mouse::Button::Left)
        });
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Available(point),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        messages
    };
    let _ = update(true, field);
    let _ = update(false, field);
    let pressed = update(true, row);
    assert!(
        !pressed
            .iter()
            .any(|message| matches!(message, Message::ChatUi(Action::ModelPicker(_, false))))
    );
    let released = update(false, row);
    assert!(released.iter().any(|message| matches!(message, Message::ChatUi(Action::Model(selected, model)) if *selected == target && model == "gpt-selected")));
}

/// A reader recalls a model by any part of its identifier, including the
/// provider prefix, and never by its capitalisation.
#[test]
fn the_model_search_matches_any_part_of_an_identifier() {
    let models = vec![
        model("anthropic/claude-sonnet-4-5", "Claude Sonnet 4.5"),
        model("openai/gpt-5-codex", "GPT-5 Codex"),
    ];
    let ids = |query: &str| {
        model_hits(&models, query)
            .into_iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids("SONNET"), vec!["anthropic/claude-sonnet-4-5"]);
    assert_eq!(ids("openai/"), vec!["openai/gpt-5-codex"]);
    assert_eq!(ids("codex"), vec!["openai/gpt-5-codex"]);
    // Typing what the row shows finds the row.
    assert_eq!(ids("Sonnet 4.5"), vec!["anthropic/claude-sonnet-4-5"]);
    assert_eq!(ids("  ").len(), 2, "an empty query lists every model");
    assert!(ids("haiku").is_empty());
}
#[test]
fn file_change_review_fits_narrow_and_wide_panes_and_names_delegated_proposals() {
    use iced::advanced::Layout;
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let key = chat::FileChangeKey {
        source: chat::FileChangeSource::Subagent { id: "child".into() },
        path: "src/renamed.rs".into(),
    };
    let mut snapshot = (*runtime.snapshot).clone();
    snapshot.file_changes = Arc::new(chat::FileChangesSummary {
        total_files: 1,
        coverage: chat::FileChangesCoverage {
            has_unloaded_history: true,
            has_imported_history: true,
            has_incomplete_delegated_history: true,
            ..chat::FileChangesCoverage::default()
        },
        files: vec![chat::FileChangeSummary {
            key: key.clone(),
            resolved_path: None,
            ownership_unverified: true,
            revision: 1,
            kind: chat::ChangeKind::Renamed {
                from: "src/old.rs".into(),
            },
            succeeded: 0,
            pending: 1,
            failed: 0,
            additions: None,
            deletions: None,
            imported: 1,
            patch_too_large: false,
        }],
        ..chat::FileChangesSummary::default()
    });
    runtime.snapshot = Arc::new(snapshot);
    runtime.changes.open = true;
    let renderer = crate::app::tests::headless_renderer();
    for width in [360.0, 670.0, 960.0] {
        runtime.changes.back();
        let mut element = runtime.changes_view(width);
        let (tree, node) = laid_out(&mut element, &renderer, iced::Size::new(width, 600.0));
        assert!(
            node.size().width <= width,
            "review must fit a narrow split pane"
        );
        let accessible = element.as_widget().a11y_nodes(
            Layout::new(&node),
            &tree,
            iced::mouse::Cursor::Unavailable,
        );
        let labels: Vec<_> = a11y_nodes(&accessible)
            .filter_map(|node| node.node().label().map(str::to_owned))
            .collect();
        for expected in [
            "Files changed",
            "Proposed edit",
            // An agent the conversation does not list is named only as a
            // subagent: its ID is not a name to show.
            "Subagent",
            "pending",
            "from src/old.rs",
            "Close",
        ] {
            assert!(
                labels.iter().any(|label| label.contains(expected)),
                "{width}: missing {expected}: {labels:?}"
            );
        }
        assert!(
            !labels.iter().any(|label| label.contains("child")),
            "{width}: {labels:?}"
        );
        assert!(
            !labels.iter().any(|label| label == "Open file"),
            "unresolved child-relative paths must not route to the parent"
        );
        drop(element);
        runtime.changes.select(key.clone());
        let mut selected = runtime.changes_view(width);
        let (selected_tree, selected_node) =
            laid_out(&mut selected, &renderer, iced::Size::new(width, 600.0));
        let selected_accessible = selected.as_widget().a11y_nodes(
            Layout::new(&selected_node),
            &selected_tree,
            iced::mouse::Cursor::Unavailable,
        );
        let nodes: Vec<_> = a11y_nodes(&selected_accessible).collect();
        if width < 560.0 {
            assert!(
                nodes
                    .iter()
                    .any(|node| node.node().label() == Some("Back to files")),
                "narrow detail view needs a visible return to the file list"
            );
            assert!(
                !nodes.iter().any(|node| node
                    .node()
                    .label()
                    .is_some_and(|label| label.starts_with("View reported edits for"))),
                "narrow panes switch to the detail instead of stacking both scrollers"
            );
        } else {
            let file = nodes
                .iter()
                .find(|node| {
                    node.node()
                        .label()
                        .is_some_and(|label| label.starts_with("View reported edits for"))
                })
                .and_then(|node| node.node().bounds())
                .expect("file list stays mounted beside the detail");
            let detail = nodes
                .iter()
                .find(|node| node.node().label() == Some("The file location was not reported."))
                .and_then(|node| node.node().bounds())
                .expect("selected file detail is mounted");
            assert!(
                file.x1 <= detail.x0,
                "{width}: default-width files and edits must sit side by side"
            );
        }
        drop(selected);
        let mut full = view_at(&runtime, width);
        let (full_tree, full_node) = laid_out(&mut full, &renderer, iced::Size::new(width, 600.0));
        let accessible = full.as_widget().a11y_nodes(
            Layout::new(&full_node),
            &full_tree,
            iced::mouse::Cursor::Unavailable,
        );
        assert!(
            !a11y_nodes(&accessible).any(|node| node
                .node()
                .label()
                .is_some_and(|name| name.starts_with("Reported edits 1"))),
            "file review must not add a permanent footer action"
        );
        // The draft field stands for the composer: an empty draft
        // offers no Send to look for.
        for label in ["Message", "Close"] {
            let bounds = a11y_nodes(&accessible)
                .find(|node| {
                    node.node().label().is_some_and(|name| {
                        if label == "Message" {
                            name == label
                        } else {
                            name.starts_with(label)
                        }
                    })
                })
                .and_then(|node| node.node().bounds())
                .unwrap_or_else(|| panic!("{width}: {label} must remain mounted"));
            assert!(
                bounds.y0 >= 0.0 && bounds.y1 <= 600.0 && bounds.y1 > bounds.y0,
                "{width}: {label} must remain visible in a 600px window: {bounds:?}"
            );
        }
    }
}

#[test]
fn a_reported_patch_is_drawn_as_rows_that_fit_and_name_their_controls() {
    use iced::advanced::Layout;
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let key = chat::FileChangeKey {
        source: chat::FileChangeSource::Conversation,
        path: "src/handlers.rs".into(),
    };
    // Two changes 30 lines apart, so the unchanged run between them folds,
    // and more rows than a patch shows until it is asked to show them all.
    let mut diff = String::from("@@ -1,40 +1,42 @@\n-fn first() {}\n+fn first() -> u8 { 0 }\n");
    for line in 2..=31 {
        diff.push_str(&format!(" let step_{line} = {line};\n"));
    }
    diff.push_str("+    tracing::debug!(\"handled\");\n+    tracing::debug!(\"twice\");\n");
    for line in 32..=40 {
        diff.push_str(&format!(" let step_{line} = {line};\n"));
    }
    runtime.changes.show_page(chat::FileChangePage {
        request_id: 0,
        key: key.clone(),
        revision: 1,
        patches: vec![chat::FileChangePatch {
            lines: chat::LineOrigin::File,
            item_id: "edit-1".into(),
            kind: chat::ChangeKind::Updated,
            status: chat::ToolStatus::Succeeded,
            imported: false,
            ownership_unverified: false,
            offset: 0,
            total_bytes: diff.len(),
            diff,
            patch_too_large: false,
        }],
        next: None,
        error: None,
    });
    let renderer = crate::app::tests::headless_renderer();
    let labels = |runtime: &Runtime, width: f32| {
        let mut element = runtime.changes_view(width);
        let (tree, node) = laid_out(&mut element, &renderer, iced::Size::new(width, 600.0));
        assert!(node.size().width <= width, "{width}: the patch must fit");
        let accessible = element.as_widget().a11y_nodes(
            Layout::new(&node),
            &tree,
            iced::mouse::Cursor::Unavailable,
        );
        a11y_nodes(&accessible)
            .filter_map(|node| node.node().label().map(str::to_owned))
            .collect::<Vec<_>>()
    };
    for width in [360.0, 960.0] {
        let labels = labels(&runtime, width);
        for expected in ["Show 24 unchanged lines", "Show all 43 lines", "Copy patch"] {
            assert!(
                labels.iter().any(|label| label.contains(expected)),
                "{width}: missing {expected}: {labels:?}"
            );
        }
    }
    runtime
        .changes
        .patch_view
        .apply(crate::app::chat_ui::patch_view::Event::ShowMore);
    let labels = labels(&runtime, 960.0);
    assert!(
        !labels
            .iter()
            .any(|label| label.contains("Show all") || label.contains("unchanged")),
        "showing all leaves nothing folded or capped: {labels:?}"
    );
}
#[test]
fn narrow_file_review_restores_actual_scroll_on_back_after_the_old_ui_operation_misses() {
    use iced::advanced::{
        layout,
        widget::{Id, Operation, Tree},
    };
    struct Offset {
        id: Id,
        y: Option<f32>,
    }
    impl Operation for Offset {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn scrollable(
            &mut self,
            id: Option<&Id>,
            _: iced::Rectangle,
            _: iced::Rectangle,
            translation: iced::Vector,
            _: &mut dyn iced::advanced::widget::operation::scrollable::Scrollable,
        ) {
            if id == Some(&self.id) {
                self.y = Some(translation.y);
            }
        }
    }
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let key = chat::FileChangeKey {
        source: chat::FileChangeSource::Conversation,
        path: "src/file-036.rs".into(),
    };
    let rows = (0..128)
        .map(|index| chat::FileChangeSummary {
            key: chat::FileChangeKey {
                source: chat::FileChangeSource::Conversation,
                path: format!("src/file-{index:03}.rs"),
            },
            resolved_path: Some(format!("/project/src/file-{index:03}.rs")),
            revision: 1,
            kind: chat::ChangeKind::Updated,
            succeeded: 1,
            pending: 0,
            failed: 0,
            additions: Some(1),
            deletions: Some(1),
            imported: 0,
            ownership_unverified: false,
            patch_too_large: false,
        })
        .collect();
    let summary = chat::FileChangesSummary {
        request_id: 42,
        revision: 1,
        files: rows,
        total_files: 128,
        applied_files: 128,
        ..Default::default()
    };
    Arc::make_mut(&mut runtime.snapshot).file_changes = Arc::new(summary.clone());
    runtime.changes.list = Some(summary);
    runtime.changes.show();
    runtime.changes.list_scroll.set(1000.0);
    let id = card_control_id(runtime.target.card, "chat-changes-files");
    let renderer = crate::app::tests::headless_renderer();
    let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(360.0, 600.0));
    let viewport = iced::Rectangle::with_size(iced::Size::new(360.0, 600.0));
    let mut files = runtime.changes_view(360.0);
    let mut tree = Tree::new(files.as_widget());
    let node = files.as_widget_mut().layout(&mut tree, &renderer, &limits);
    let offset = operated(
        &mut files,
        &mut tree,
        &node,
        &renderer,
        Offset {
            id: id.clone(),
            y: None,
        },
    );
    assert_eq!(offset.y, Some(1000.0));
    // Mount an older kept copy at 1000.0 (layout only — no prior update event!),
    // then wheel the active list down: list_scroll updates directly with 0
    // messages, and even the kept copy's very first redraw never clobbers the
    // live offset (#8003).
    use iced::advanced::{Layout, Shell, clipboard};
    let mut kept_view = runtime.changes_view(360.0);
    let mut kept_tree = Tree::new(kept_view.as_widget());
    let kept_node = kept_view
        .as_widget_mut()
        .layout(&mut kept_tree, &renderer, &limits);
    let redraw = iced::Event::Window(iced::window::Event::RedrawRequested(
        iced::time::Instant::now(),
    ));
    let mut messages = Vec::new();
    let wheel = iced::Event::Mouse(iced::mouse::Event::WheelScrolled {
        delta: iced::mouse::ScrollDelta::Pixels { x: 0.0, y: -48.0 },
    });
    files.as_widget_mut().update(
        &mut tree,
        &wheel,
        Layout::new(&node),
        iced::mouse::Cursor::Available(iced::Point::new(180.0, 180.0)),
        &renderer,
        &mut clipboard::Null,
        &mut Shell::new(&mut messages),
        &viewport,
    );
    assert!(
        messages.is_empty(),
        "wheeling the changes list must emit 0 messages: {messages:?}"
    );
    assert_eq!(runtime.changes.list_scroll.get(), 1048.0);
    kept_view.as_widget_mut().update(
        &mut kept_tree,
        &redraw,
        Layout::new(&kept_node),
        iced::mouse::Cursor::Unavailable,
        &renderer,
        &mut clipboard::Null,
        &mut Shell::new(&mut messages),
        &viewport,
    );
    assert_eq!(
        runtime.changes.list_scroll.get(),
        1048.0,
        "an older kept copy redrawing cannot clobber the live changes offset"
    );
    drop(kept_view);
    drop(files);
    runtime.changes.select(key);
    assert_eq!(runtime.changes.list_scroll.get(), 1048.0);
    let mut detail = runtime.changes_view(360.0);
    tree.diff(detail.as_widget_mut());
    let node = detail.as_widget_mut().layout(&mut tree, &renderer, &limits);
    operated(
        &mut detail,
        &mut tree,
        &node,
        &renderer,
        iced::advanced::widget::operation::scrollable::scroll_to::<()>(
            id.clone(),
            iced::widget::scrollable::AbsoluteOffset {
                x: None,
                y: Some(1048.0),
            },
        ),
    );
    let absent = operated(
        &mut detail,
        &mut tree,
        &node,
        &renderer,
        Offset {
            id: id.clone(),
            y: None,
        },
    );
    assert_eq!(
        absent.y, None,
        "an operation before list remount cannot restore it"
    );
    drop(detail);
    runtime.changes.back();
    assert_eq!(runtime.changes.list_scroll.get(), 1048.0);
    let mut files = runtime.changes_view(360.0);
    tree.diff(files.as_widget_mut());
    let node = files.as_widget_mut().layout(&mut tree, &renderer, &limits);
    let restored = operated(
        &mut files,
        &mut tree,
        &node,
        &renderer,
        Offset {
            id: id.clone(),
            y: None,
        },
    );
    assert_eq!(
        restored.y,
        Some(1048.0),
        "first remount layout restores the real widget offset without any follow-up task"
    );
    operated(
        &mut files,
        &mut tree,
        &node,
        &renderer,
        iced::advanced::widget::operation::scrollable::scroll_to::<()>(
            id.clone(),
            iced::widget::scrollable::AbsoluteOffset {
                x: None,
                y: Some(1100.0),
            },
        ),
    );
    let node = files.as_widget_mut().layout(&mut tree, &renderer, &limits);
    let unchanged = operated(
        &mut files,
        &mut tree,
        &node,
        &renderer,
        Offset { id, y: None },
    );
    assert_eq!(
        unchanged.y,
        Some(1100.0),
        "later layouts cannot reset newer widget scroll before its callback arrives"
    );
}
#[test]
fn busy_composer_escape_dismisses_actions_before_interrupting() {
    use iced::advanced::{Layout, Shell, clipboard};

    let renderer = crate::app::tests::headless_renderer();
    let viewport = iced::Rectangle::with_size(iced::Size::new(620.0, 720.0));
    for (actions_open, fork_open) in [(false, false), (true, false), (true, true)] {
        let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
        let snapshot = Arc::make_mut(&mut runtime.snapshot);
        snapshot.ready = true;
        snapshot.busy = true;
        snapshot.capabilities.branch = true;
        snapshot.capabilities.compact = true;
        runtime.composer_actions = actions_open;
        // An already-open fork picker can remain visible as a turn starts.
        runtime.branch_picker = fork_open;
        let target = runtime.target;
        let mut element = view_at(&runtime, viewport.width);
        let (mut tree, node) = laid_out(&mut element, &renderer, viewport.size());
        operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            iced::advanced::widget::operation::focusable::focus::<()>(card_control_id(
                target.card,
                "chat-composer",
            )),
        );
        let escape = iced::Event::Keyboard(coded_key(
            keyboard::key::Named::Escape,
            keyboard::key::Code::Escape,
        ));
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &escape,
            Layout::new(&node),
            iced::mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        if actions_open {
            assert!(messages.iter().any(|message| matches!(
                message,
                Message::ChatUi(Action::ComposerActions(actual, false)) if *actual == target
            )));
            assert!(
                !messages
                    .iter()
                    .any(|message| matches!(message, Message::ChatUi(Action::Interrupt(..))))
            );
        } else {
            assert!(
                messages.iter().any(|message| matches!(
                    message,
                    Message::ChatUi(Action::Interrupt(actual)) if *actual == target
                )),
                "the focused busy composer otherwise handles Escape as interruption"
            );
        }
    }
}

#[test]
fn busy_composer_escape_closes_find_before_interrupting() {
    use iced::advanced::{Layout, Shell, clipboard};

    let renderer = crate::app::tests::headless_renderer();
    let viewport = iced::Rectangle::with_size(iced::Size::new(620.0, 720.0));
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.ready = true;
    snapshot.busy = true;
    runtime.find = Some("needle".into());
    let target = runtime.target;
    let mut element = view_at(&runtime, viewport.width);
    let (mut tree, node) = laid_out(&mut element, &renderer, viewport.size());
    operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        iced::advanced::widget::operation::focusable::focus::<()>(card_control_id(
            target.card,
            "chat-composer",
        )),
    );
    let escape = iced::Event::Keyboard(coded_key(
        keyboard::key::Named::Escape,
        keyboard::key::Code::Escape,
    ));
    let mut messages = Vec::new();
    element.as_widget_mut().update(
        &mut tree,
        &escape,
        Layout::new(&node),
        iced::mouse::Cursor::Unavailable,
        &renderer,
        &mut clipboard::Null,
        &mut Shell::new(&mut messages),
        &viewport,
    );
    assert!(
        messages.iter().any(|message| matches!(
            message,
            Message::ChatUi(Action::CloseFind(actual)) if *actual == target
        )),
        "Escape from the composer closes Find first: {messages:?}"
    );
    assert!(
        !messages
            .iter()
            .any(|message| matches!(message, Message::ChatUi(Action::Interrupt(..)))),
        "Escape must not interrupt the running turn while Find is open"
    );
}

#[test]
fn switching_review_and_fork_popover_keeps_the_composer_visible_at_600px() {
    use iced::advanced::Layout;
    let (mut live, _handle) = frame_cost::live_runtime(&[]);
    let mut app = crate::app::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    live.target.card = card;
    let target = live.target;
    let snapshot = Arc::make_mut(&mut live.snapshot);
    snapshot.ready = true;
    snapshot.capabilities.branch = true;
    Arc::make_mut(&mut snapshot.file_changes).total_files = 1;
    app.card_state_mut(card).unwrap().kind = CardKind::Chat(live.session.clone());
    app.cards.insert(card, CardRuntime::Chat(Box::new(live)));
    let renderer = crate::app::tests::headless_renderer();
    for mode in [
        Action::ChangesPicker(target, true),
        Action::BranchPicker(target, true),
        Action::ChangesPicker(target, true),
    ] {
        drop(app.handle_chat_ui(mode));
        let Some(CardRuntime::Chat(runtime)) = app.cards.get(&card) else {
            panic!("fixture chat");
        };
        assert_ne!(
            runtime.changes.open, runtime.branch_picker,
            "only the selected inline panel is open"
        );
        for width in [360.0, 670.0] {
            let mut element = view_with(runtime, &app.settings.keyboard_shortcuts, width);
            let (tree, node) = laid_out(&mut element, &renderer, iced::Size::new(width, 600.0));
            let accessible = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                iced::mouse::Cursor::Unavailable,
            );
            let bounds = a11y_nodes(&accessible)
                .find(|node| node.node().label() == Some("Message"))
                .and_then(|node| node.node().bounds())
                .expect("composer draft field remains mounted");
            assert!(
                bounds.y0 >= 0.0 && bounds.y1 <= 600.0 && bounds.y1 > bounds.y0,
                "{width}: inline panels must not push the composer out of the window: {bounds:?}"
            );
        }
    }
}

/// The keyboard stays in the `+` menu's search while the arrows mark a row,
/// so the search names that row to a screen reader.
#[test]
fn the_composer_menu_search_names_the_marked_row_to_assistive_technologies() {
    use iced_accessibility::{
        A11yId, IdEq,
        accesskit::{NodeId, Role},
    };
    let renderer = crate::app::tests::headless_renderer();
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.ready = true;
    snapshot.commands = ["/review", "/status"]
        .map(|name| chat::SlashCommand {
            name: name.into(),
            description: String::new(),
        })
        .into();
    runtime.composer_actions = true;
    runtime.composer_search_focused = true;
    let row = runtime
        .step_composer_menu(false, false, false)
        .expect("a second row to mark");
    let marked = {
        let entries = runtime.composer_menu(false, false);
        runtime.composer_menu_controls(&entries)[row].clone()
    };
    let marked = NodeId::from(A11yId::from(marked));
    let mut menu = runtime.composer_menu_view(false, false);
    let (tree, node) = laid_out(&mut menu, &renderer, iced::Size::new(500.0, 600.0));
    let accessible = menu.as_widget().a11y_nodes(
        iced::advanced::Layout::new(&node),
        &tree,
        iced::mouse::Cursor::Unavailable,
    );
    let search = a11y_nodes(&accessible)
        .find(|node| node.node().role() == Role::EditableComboBox)
        .expect("the search reads as a combo box");
    assert_eq!(search.node().active_descendant(), Some(marked));
    let id = A11yId::from(marked);
    let option = a11y_nodes(&accessible)
        .find(|node| IdEq::eq(node.id(), &id))
        .expect("the marked row is in the tree");
    assert_eq!(option.node().role(), Role::ListBoxOption);
    assert_eq!(option.node().is_selected(), Some(true));
}

#[test]
fn composer_plus_and_completion_menus_omit_redundant_command_and_file_badges() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.capabilities.attachments = true;
    snapshot.commands = vec![chat::SlashCommand {
        name: "permissions".into(),
        description: "Resolve blocked tools and manage permissions".into(),
    }];
    snapshot.skills = vec![chat::Skill {
        name: "review".into(),
        invocation: "$review".into(),
        description: "Review the current branch".into(),
    }];
    runtime.composer_actions = true;
    runtime.composer_search_focused = true;
    let mut menu = runtime.composer_menu_view(false, false);
    let shown = texts(&mut menu, iced::Size::new(500.0, 600.0));
    assert!(
        !shown.iter().any(|text| text == "Command"),
        "+ menu must not repeat 'Command' on every slash-command row: {shown:?}"
    );
    assert!(
        shown.iter().any(|text| text == "Skill"),
        "+ menu keeps a quiet 'Skill' tag beside commands: {shown:?}"
    );

    // `@` file completion omits "Worktree file" / "File" and splits nested
    // paths into filename + parent directory, while root files stay whole.
    let nested = completion::Candidate {
        kind: completion::Kind::File,
        name: "crates/cagents-ui/src/app/chat_ui/view.rs",
        also: &[],
        insertion: std::borrow::Cow::Borrowed("crates/cagents-ui/src/app/chat_ui/view.rs"),
        description: "",
    };
    let mut file_row = completion_row(
        nested,
        crate::ui_controls::listbox::option_id("test.file"),
        false,
        false,
        None,
    );
    let file_texts = texts(&mut file_row, iced::Size::new(400.0, 80.0));
    assert!(
        file_texts.iter().any(|text| text == "view.rs")
            && file_texts
                .iter()
                .any(|text| text == "crates/cagents-ui/src/app/chat_ui"),
        "@ file row should show filename and parent directory: {file_texts:?}"
    );
    assert!(
        !file_texts
            .iter()
            .any(|text| text == "File" || text == "Worktree file"),
        "@ file row must not repeat File / Worktree file: {file_texts:?}"
    );

    let root_file = completion::Candidate {
        kind: completion::Kind::File,
        name: "Cargo.toml",
        also: &[],
        insertion: std::borrow::Cow::Borrowed("Cargo.toml"),
        description: "",
    };
    let mut root_row = completion_row(
        root_file,
        crate::ui_controls::listbox::option_id("test.root"),
        false,
        false,
        None,
    );
    let root_texts = texts(&mut root_row, iced::Size::new(400.0, 80.0));
    assert!(
        root_texts.iter().any(|text| text == "Cargo.toml"),
        "@ root file row should keep its filename whole: {root_texts:?}"
    );

    // A long skill name keeps its trailing Skill badge intact at narrow widths.
    let long_skill = completion::Candidate {
        kind: completion::Kind::Skill,
        name: "/mcp__github__create_or_update_file_contents_long_skill_name",
        also: &[],
        insertion: std::borrow::Cow::Borrowed(
            "/mcp__github__create_or_update_file_contents_long_skill_name",
        ),
        description: "Update repository files",
    };
    let mut skill_row = completion_row(
        long_skill,
        crate::ui_controls::listbox::option_id("test.skill"),
        false,
        true,
        None,
    );
    let renderer = crate::app::tests::headless_renderer();
    let (mut tree, node) = laid_out(&mut skill_row, &renderer, iced::Size::new(240.0, 40.0));
    let placed = operated(
        &mut skill_row,
        &mut tree,
        &node,
        &renderer,
        PlacedTexts::default(),
    )
    .0;
    let skill_bounds = placed
        .iter()
        .find_map(|(text, bounds)| (text == "Skill").then_some(*bounds))
        .expect("leading / skill row must keep its Skill badge");
    assert!(
        skill_bounds.width > 12.0
            && skill_bounds.height <= design::LINE_CAPTION + 0.5
            && skill_bounds.x + skill_bounds.width <= 240.0,
        "Skill badge must stay single-line and unclipped inside 240px: {skill_bounds:?}"
    );
    let name_bounds = placed
        .iter()
        .find_map(|(text, bounds)| {
            text.contains("mcp__github__create_or_update")
                .then_some(*bounds)
        })
        .expect("long skill name must render");
    assert!(
        name_bounds.x + name_bounds.width <= skill_bounds.x,
        "faded skill name ({name_bounds:?}) must not overlap Skill badge ({skill_bounds:?})"
    );
}

/// The composer is one row, `+ | draft | send | stop`, at every width.
/// Send is offered only for a draft, and a busy conversation always
/// offers Stop after it.
#[test]
fn composer_is_one_row_and_offers_stop_while_busy_with_an_empty_draft() {
    use iced::advanced::Layout;
    let renderer = crate::app::tests::headless_renderer();
    for width in [280.0_f32, 670.0] {
        for busy in [false, true] {
            for draft in ["", "Fix the test", "first line\nsecond line"] {
                let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
                let snapshot = Arc::make_mut(&mut runtime.snapshot);
                snapshot.busy = busy;
                snapshot.capabilities.attachments = true;
                snapshot.capabilities.compact = true;
                runtime.replace_draft(text_editor::Content::with_text(draft));
                let mut element = view_at(&runtime, width);
                let (tree, node) = laid_out(&mut element, &renderer, iced::Size::new(width, 700.0));
                let accessible = element.as_widget().a11y_nodes(
                    Layout::new(&node),
                    &tree,
                    iced::mouse::Cursor::Unavailable,
                );
                let controls: Vec<_> = a11y_nodes(&accessible)
                    .filter_map(|node| {
                        let label = node.node().label()?;
                        [
                            "Attach files and more actions",
                            "Message",
                            "Send message",
                            "Stop the turn",
                            "Send while it works",
                            "Send when it's done",
                        ]
                        .iter()
                        .any(|name| label.starts_with(name))
                        .then(|| (label.to_owned(), node.node().bounds().unwrap()))
                    })
                    .collect();
                let state = format!("{width}px busy={busy} draft={draft:?}");
                let find = |name: &str| {
                    controls
                        .iter()
                        .find(|(label, _)| label.starts_with(name))
                        .map(|(_, bounds)| *bounds)
                };
                let plus = find("Attach files and more actions")
                    .unwrap_or_else(|| panic!("{state}: `+` leads the row: {controls:?}"));
                let editor = controls
                    .iter()
                    .find(|(label, _)| label == "Message")
                    .map(|(_, bounds)| *bounds)
                    .unwrap_or_else(|| panic!("{state}: the draft: {controls:?}"));
                let send = find("Send message")
                    .or_else(|| find("Send while it works"))
                    .or_else(|| find("Send when it's done"));
                let stop = find("Stop the turn");
                let trailing = match (busy, draft.is_empty()) {
                    (false, true) => {
                        assert!(stop.is_none(), "{state}: idle has nothing to stop");
                        assert!(
                            send.is_none(),
                            "{state}: an empty draft offers no send: {controls:?}"
                        );
                        None
                    }
                    (false, false) => {
                        assert!(stop.is_none(), "{state}: idle has nothing to stop");
                        Some(send.unwrap_or_else(|| panic!("{state}: Send: {controls:?}")))
                    }
                    (true, true) => {
                        assert!(
                            send.is_none(),
                            "{state}: an empty draft offers no send: {controls:?}"
                        );
                        Some(stop.unwrap_or_else(|| panic!("{state}: Stop: {controls:?}")))
                    }
                    (true, false) => {
                        assert!(
                            stop.is_none(),
                            "{state}: the follow-up's send takes Stop's place: {controls:?}"
                        );
                        Some(send.unwrap_or_else(|| {
                            panic!("{state}: the follow-up can be sent: {controls:?}")
                        }))
                    }
                };
                // One row: `+` before the draft, the trailing controls
                // after it, and all beside the draft's last line.
                assert!(plus.x1 <= editor.x0, "{state}: {plus:?} {editor:?}");
                if let Some(trailing) = trailing {
                    assert!(editor.x1 <= trailing.x0, "{state}: {editor:?} {trailing:?}");
                }
                for control in std::iter::once(plus).chain(trailing) {
                    assert!(
                        control.y0 >= editor.y0 && control.y1 <= editor.y1,
                        "{state}: controls sit inside the draft's row: {control:?} {editor:?}"
                    );
                }
                if !draft.contains('\n') {
                    // A single line reserves no toolbar row beneath it.
                    assert!(
                        editor.y1 - editor.y0
                            <= f64::from(design::PRIMARY_CONTROL_SIZE + 2.0 * space::XS),
                        "{state}: {editor:?}"
                    );
                    let middle = (editor.y0 + editor.y1) / 2.0;
                    assert!(
                        std::iter::once(plus)
                            .chain(trailing)
                            .all(|control| ((control.y0 + control.y1) / 2.0 - middle).abs() < 1.0),
                        "{state}: controls center on a single line"
                    );
                }
            }
        }
    }
}

/// The label and description of every accessible node inside `element`.
fn described_element(
    element: &mut Element<'_, Message>,
    size: iced::Size,
) -> Vec<(String, String)> {
    use iced::advanced::Layout;
    let renderer = crate::app::tests::headless_renderer();
    let (tree, node) = laid_out(element, &renderer, size);
    let accessible =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, iced::mouse::Cursor::Unavailable);
    a11y_nodes(&accessible)
        .map(|node| {
            (
                node.node().label().unwrap_or_default().to_owned(),
                node.node().description().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

/// The label and description of everything `runtime` shows.
fn described(runtime: &Runtime) -> Vec<(String, String)> {
    described_element(&mut view_at(runtime, 960.0), iced::Size::new(960.0, 900.0))
}

/// Where the provider spares background subagents, Stop asks nothing and
/// says that they keep running.
#[test]
fn stop_says_which_subagents_keep_running() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.busy = true;
    snapshot.capabilities.interrupt_stops_background = false;
    for (id, says) in [
        ("scout", "Its background subagent keeps running."),
        ("planner", "Its 2 background subagents keep running."),
    ] {
        Arc::make_mut(&mut runtime.snapshot)
            .subagents
            .push(chat::Subagent {
                model: None,
                waiting: false,
                detail: String::new(),
                id: id.into(),
                kind: String::new(),
                description: String::new(),
                status: chat::ToolStatus::Running,
                background: true,
                items: Vec::new(),
            });
        let nodes = described(&runtime);
        assert!(
            nodes
                .iter()
                .any(|(label, description)| label.starts_with("Stop the turn")
                    && description.ends_with(says)),
            "{nodes:?}"
        );
    }
}

/// Stop and Send now are the two ways to reach a working turn, and each
/// says how it differs from the other: Stop ends the turn and what it
/// started, Send now cancels nothing.
#[test]
fn stop_and_send_now_each_say_what_the_other_does() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.busy = true;
    snapshot.capabilities.queue_remove = true;
    snapshot.capabilities.send_queued_now = true;
    snapshot.capabilities.interrupt_stops_background = true;
    snapshot.queued_messages = vec![chat::QueuedMessage::new("a".into(), "First".into())];
    let nodes = described(&runtime);
    let stop = nodes
        .iter()
        .find(|(label, _)| label.starts_with("Stop the turn"))
        .unwrap_or_else(|| panic!("Stop: {nodes:?}"));
    assert!(
        stop.1.ends_with(
            "Queued messages return to the composer. Send now delivers them without \
                 stopping the turn."
        ),
        "{stop:?}"
    );
    let send_now = nodes
        .iter()
        .find(|(label, _)| label == "Send the queued message now")
        .unwrap_or_else(|| panic!("Send now: {nodes:?}"));
    assert!(
        send_now.1.contains("keep running") && send_now.1.contains("Stop ends the turn"),
        "{send_now:?}"
    );
    assert!(
        send_now
            .1
            .ends_with("With nothing typed, Enter does the same."),
        "{send_now:?}"
    );
}

/// When the queue heading counts more rows than Send now can deliver (such as
/// app-held follow-ups, other senders' work, or messages already with the
/// provider), the Send now tooltip explains why the counts differ.
#[test]
fn send_now_tooltip_explains_when_fewer_messages_can_go_now() {
    let send_now_tip = |runtime: &Runtime| {
        described(runtime)
            .into_iter()
            .find(|(label, _)| {
                label == "Send the queued message now"
                    || (label.starts_with("Send the ") && label.ends_with(" queued messages now"))
            })
            .expect("Send now button")
            .1
    };

    // App-held follow-up beside two provider-queued messages -> "3 queued" / "Send 2 now".
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.busy = true;
    snapshot.capabilities.queue_remove = true;
    snapshot.capabilities.send_queued_now = true;
    snapshot.queued_messages = vec![
        chat::QueuedMessage::new("a".into(), "First".into()),
        chat::QueuedMessage::new("b".into(), "Second".into()),
    ];
    let equal_tip = send_now_tip(&runtime);
    assert!(
        !equal_tip.contains("held here") && !equal_tip.contains("Only "),
        "{equal_tip}"
    );

    runtime.followups.push(super::super::Followup::new(
        1,
        "Local follow-up".into(),
        Vec::new(),
        None,
    ));
    let held_one = send_now_tip(&runtime);
    assert!(
        held_one
            .contains("The other message is held here until this turn ends, so it can't go early."),
        "{held_one}"
    );
    assert!(
        held_one.ends_with("With nothing typed, Enter does the same."),
        "{held_one}"
    );

    runtime.followups.push(super::super::Followup::new(
        2,
        "Second follow-up".into(),
        Vec::new(),
        None,
    ));
    let held_two = send_now_tip(&runtime);
    assert!(
        held_two
            .contains("The other 2 are held here until this turn ends, so they can't go early."),
        "{held_two}"
    );

    // Mixed excluded causes (app-held follow-ups + another sender's work).
    runtime.waiting_work = waiting_on([(lead(), "From lead")]);
    let mixed = send_now_tip(&runtime);
    assert!(
        mixed.contains("Only 2 of the 5 queued messages can be sent now."),
        "{mixed}"
    );

    // Only another sender's work excluded -> matches Stop's wording.
    runtime.followups.clear();
    let others_only = send_now_tip(&runtime);
    assert!(
        others_only.contains("What others sent stays queued."),
        "{others_only}"
    );

    // Already with the provider.
    runtime.waiting_work = Default::default();
    let mut with_agent = chat::QueuedMessage::new("c".into(), "Already handed over".into());
    with_agent.delivery = chat::QueueDelivery::WithAgent;
    Arc::make_mut(&mut runtime.snapshot)
        .queued_messages
        .push(with_agent);
    let handed_over = send_now_tip(&runtime);
    assert!(
        handed_over.contains("The other message is already with Claude Code."),
        "{handed_over}"
    );

    // Transitioning keeps only the transitioning reason.
    let mut control = runtime
        .send_now_control(true, true, 3, 900.0)
        .expect("transitioning control");
    let transitioning_nodes = described_element(&mut control, iced::Size::new(900.0, 100.0));
    assert!(
        transitioning_nodes
            .iter()
            .any(|(_, tip)| tip.contains("finish changing") && !tip.contains("already with")),
        "{transitioning_nodes:?}"
    );
}

/// An agent started, a step, a thought and a report are each a line of the
/// timeline by the one rule, so the space between any two of them is the
/// one gap between lines, the same gap a group of steps puts between its
/// rows; only prose and an exchange's opening set themselves apart.
#[test]
fn every_timeline_row_is_a_line_by_the_one_rhythm_rule() {
    let item = |content| chat::Item {
        id: "item".into(),
        role: chat::Role::Assistant,
        content,
        started_at: None,
        at: None,
    };
    let started = item(ItemContent::Tool {
        name: "Agent".into(),
        input: serde_json::json!({
            "subagent_type": "general-purpose",
            "description": "Design",
            "prompt": "Draft a design",
        })
        .to_string(),
        output: String::new(),
        status: chat::ToolStatus::Succeeded,
    });
    let thought = item(ItemContent::Text {
        text: "**Weighing the drafts**".into(),
        thinking: true,
        phase: chat::Phase::Commentary,
    });
    let answer = item(ItemContent::Text {
        text: "Done.".into(),
        thinking: false,
        phase: chat::Phase::Final,
    });
    // A started agent is drawn as a card among the prose.
    assert_eq!(
        Rhythm::of(&started, turn::slot_of(&started), true),
        Rhythm::Line
    );
    assert_eq!(Rhythm::of(&started, turn::Slot::Step, false), Rhythm::Line);
    assert_eq!(
        Rhythm::of(&thought, turn::Slot::Thinking, false),
        Rhythm::Line
    );
    assert_eq!(Rhythm::Line.gap(Rhythm::Line), step::GAP_XS);
    assert_eq!(Rhythm::Line.gap(Rhythm::Block), step::GAP_M);
    assert_eq!(Rhythm::Block.gap(Rhythm::Line), step::GAP_M);
    // A message's actions are beneath it whatever comes next, and it has as
    // much above it, whether the agent goes on from it or stops there.
    for slot in [turn::Slot::Prose, turn::Slot::Commentary] {
        assert_eq!(Rhythm::of(&answer, slot, false), Rhythm::Message);
    }
    let others = [
        Rhythm::Line,
        Rhythm::Block,
        Rhythm::Message,
        Rhythm::Opening,
    ];
    for other in others {
        assert_eq!(Rhythm::Message.gap(other), step::GAP_L);
        assert_eq!(other.gap(Rhythm::Message), step::GAP_L);
        assert_eq!(other.gap(Rhythm::Opening), step::GAP_L);
    }
    // So they are beneath the last row of one drawn as several, which keep
    // together.
    let part = Rhythm::Continuation {
        seam: logical_prose::Seam::Paragraph,
    };
    assert_eq!(part.gap(Rhythm::Line), step::GAP_L);
    assert_eq!(Rhythm::Message.gap(part), space::S);
    // Before it is measured, a line is taken to be one timeline row, and
    // the gap after it completes the pitch the layout test measures.
    assert_eq!(
        super::row_estimate(&started, Rhythm::Line, 780.0) + step::GAP_XS,
        design::LINE_TRANSCRIPT + 3.0 * step::GAP_XS
    );
}

/// The sequence from #3119: four agents started, a thought with nothing to
/// read, a fifth agent, then the reply. Every row of the timeline sits the
/// same distance below the one before it, whether a hidden thought, a shown
/// one, a group boundary or nothing at all falls between them, and so do the
/// reports of agents that finished, though each opens an exchange; the reply
/// sits the same distance below the last row however it was reached; and the
/// rows' words, the agents' names, their states and the reply are set at one
/// size.
#[test]
#[cfg_attr(
    not(debug_assertions),
    ignore = "its widths assume the development host's fonts, not the release sandbox's"
)]
fn a_timeline_keeps_one_pitch_and_one_size_down_to_the_reply() {
    use iced::advanced::{
        layout,
        widget::{Operation, Tree},
    };
    #[derive(Default)]
    struct Probe {
        texts: Vec<(String, iced::Rectangle)>,
        reply: Option<(iced::Rectangle, f32)>,
    }
    impl Operation for Probe {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn text(
            &mut self,
            _: Option<&iced::advanced::widget::Id>,
            bounds: iced::Rectangle,
            text: &str,
        ) {
            self.texts.push((text.to_owned(), bounds));
        }
        fn custom(
            &mut self,
            _: Option<&iced::advanced::widget::Id>,
            bounds: iced::Rectangle,
            state: &mut dyn std::any::Any,
        ) {
            if let Some(state) = state.downcast_ref::<selectable_prose::State>()
                && state.plain.as_ref() == REPLY
            {
                let (_, size) = state.mounted_typography().expect("the reply is laid out");
                self.reply = Some((bounds, size.0));
            }
        }
    }
    const REPLY: &str = "All five designs are ready.";
    let item = |id: &str, role, content| chat::Item {
        id: id.into(),
        role,
        content,
        started_at: None,
        at: None,
    };
    let text = |id: &str, role, text: &str, thinking| {
        item(
            id,
            role,
            ItemContent::Text {
                text: text.into(),
                thinking,
                phase: if thinking {
                    chat::Phase::Commentary
                } else {
                    chat::Phase::Final
                },
            },
        )
    };
    let started = |id: &str, name: &str| {
        item(
            id,
            chat::Role::Assistant,
            ItemContent::Tool {
                name: "Agent".into(),
                input: serde_json::json!({
                    "subagent_type": name,
                    "description": format!("Design {id}"),
                    "prompt": "Draft a design",
                })
                .to_string(),
                output: String::new(),
                status: chat::ToolStatus::Succeeded,
            },
        )
    };
    let command = item(
        "command",
        chat::Role::Assistant,
        ItemContent::Command {
            label: "Build the fixture".into(),
            command: "make fixture".into(),
            working_directory: "/project".into(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: None,
            output: String::new(),
        },
    );
    // A second command, so that the open group is one: a lone step is
    // drawn as itself.
    let notes = item(
        "notes",
        chat::Role::Assistant,
        ItemContent::Command {
            label: "Build the notes".into(),
            command: "make notes".into(),
            working_directory: "/project".into(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: None,
            output: String::new(),
        },
    );
    // What a finished background agent reports, which opens an exchange of
    // its own and is drawn as a row of the timeline.
    let finished = |n: usize| {
        item(
            &format!("report-{n}"),
            chat::Role::User,
            ItemContent::Delivery {
                kind: chat::DeliveryKind::Report,
                from: String::new(),
                sender: String::new(),
                summary: format!("Agent \"Sidebar direction {n}\" finished"),
                body: "The design is drafted.".into(),
            },
        )
    };
    let sequence = |between: Vec<chat::Item>, reports: usize| {
        let mut items = vec![text(
            "prompt",
            chat::Role::User,
            "Draft five designs.",
            false,
        )];
        items.extend((1..=4).map(|n| started(&format!("agent-{n}"), "general-purpose")));
        items.extend(between);
        items.push(started("agent-5", "sol-design2"));
        items.extend((1..=reports).map(finished));
        items.push(text("reply", chat::Role::Assistant, REPLY, false));
        items
    };
    // A thought with nothing to read draws no row; one with a headline does.
    let thought = text("thought", chat::Role::Assistant, "", true);
    let headline = text(
        "headline",
        chat::Role::Assistant,
        "**Weighing the drafts**",
        true,
    );
    let scenarios = [
        (
            "a hidden thought between",
            sequence(vec![thought.clone()], 0),
            false,
            780.0,
        ),
        (
            "a thought between",
            sequence(vec![headline], 0),
            false,
            780.0,
        ),
        ("nothing between", sequence(Vec::new(), 0), false, 780.0),
        (
            "a group boundary",
            sequence(vec![command.clone()], 0),
            false,
            780.0,
        ),
        (
            "an open group",
            sequence(vec![command, notes], 0),
            true,
            780.0,
        ),
        (
            "agents reporting",
            sequence(vec![thought.clone()], 2),
            false,
            780.0,
        ),
        (
            "a narrow pane",
            sequence(vec![thought.clone()], 0),
            false,
            220.0,
        ),
        (
            "agents reporting in a narrow pane",
            sequence(vec![thought], 2),
            false,
            220.0,
        ),
    ];
    let renderer = crate::app::tests::headless_renderer();
    let width_at = |mut element: Element<'static, Message>| {
        let mut tree = Tree::new(element.as_widget());
        element
            .as_widget_mut()
            .layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(1000.0, 100.0)),
            )
            .size()
            .width
    };
    let mut pitches = Vec::new();
    let mut reply_gaps = Vec::new();
    for (scenario, items, open, width) in scenarios {
        let (mut runtime, _handle) = frame_cost::live_runtime(&items);
        runtime.tool_groups_expanded = open;
        let summary = runtime
            .turns
            .iter()
            .find(|turn| !turn.steps.is_empty())
            .map(|turn| turn.summary.clone());
        let mut element = view_at(&runtime, width);
        let (mut tree, node) = laid_out(&mut element, &renderer, iced::Size::new(width, 1400.0));
        let probe = operated(&mut element, &mut tree, &node, &renderer, Probe::default());
        // Each row of the timeline, by the words that start it.
        let rows: Vec<&(String, iced::Rectangle)> = probe
            .texts
            .iter()
            .filter(|(text, _)| {
                text.starts_with("Started ")
                    || text.starts_with("Sidebar direction ")
                    || text.starts_with("Thought")
                    || text.starts_with("Thinking")
                    || text.starts_with("Ran make ")
                    || text.starts_with("Weighing the drafts")
                    || summary.as_deref() == Some(text.as_str())
            })
            .collect();
        let expected =
            5 + usize::from(matches!(
                scenario,
                "a thought between" | "a group boundary" | "an open group"
            )) + 2 * usize::from(open)
                + 2 * usize::from(scenario.starts_with("agents reporting"));
        assert_eq!(rows.len(), expected, "{scenario}: {rows:?}");
        // A report names its agent as a row names any agent, in the row's
        // own words, without the provider's "Agent" and quotes, and the
        // name keeps its room: where the pane is too narrow for it and the
        // outcome both, the outcome gives way, and so does a started
        // agent's state.
        let narrow = width < 300.0;
        for (text, bounds) in &probe.texts {
            // Wide, every row's words are whole; narrow, a report's name
            // still is, its outcome and the start of what it said having
            // given way.
            if text.starts_with("Sidebar direction ")
                || !narrow && text.starts_with("Started Design agent-")
            {
                // Narrow, what a report said gives way after its name.
                let whole = match text.split_once(": ") {
                    Some((name, _)) if narrow => name,
                    _ => text.as_str(),
                };
                let natural = width_at(design::transcript(whole.to_owned()).into());
                assert!(
                    bounds.width + 0.5 >= natural,
                    "{scenario}: {text:?} is cut to {} of {natural}",
                    bounds.width
                );
            }
        }
        let outcomes = |word: &str| probe.texts.iter().filter(|(text, _)| text == word).count();
        // A report's outcome, and a started agent's state, are marked
        // beside the time rather than said, however wide the pane.
        assert_eq!(
            outcomes("finished") + outcomes("Finished"),
            0,
            "{scenario}: the outcome is a mark"
        );
        let tops: Vec<f32> = rows.iter().map(|(_, bounds)| bounds.y).collect();
        for pair in tops.windows(2) {
            pitches.push((scenario, pair[1] - pair[0]));
        }
        // Every word in the timeline's rows - verbs, names, previews and
        // states - is set in the transcript's line box.
        let (first, last) = (tops[0], *tops.last().unwrap());
        for (text, bounds) in &probe.texts {
            if bounds.y >= first && bounds.y <= last && bounds.height > 0.0 {
                assert_eq!(
                    bounds.height,
                    design::LINE_TRANSCRIPT,
                    "{scenario}: {text:?} sits in the transcript's line box"
                );
            }
        }
        let (reply, size) = probe.reply.expect("the reply is drawn");
        assert_eq!(
            size,
            design::TEXT_TRANSCRIPT,
            "{scenario}: the reply's size"
        );
        reply_gaps.push((scenario, reply.y - (last + design::LINE_TRANSCRIPT)));
    }
    let pitch = pitches[0].1;
    for (scenario, found) in &pitches {
        assert!(
            (found - pitch).abs() < 0.5,
            "{scenario}: rows {found} apart rather than {pitch}: {pitches:?}"
        );
    }
    assert_eq!(
        pitch,
        design::LINE_TRANSCRIPT + 2.0 * step::GAP_XS + step::GAP_XS,
        "a row's line box, its padding and the gap between rows"
    );
    for (scenario, gap) in &reply_gaps {
        assert_eq!(
            *gap,
            step::GAP_XS + step::GAP_L,
            "{scenario}: the reply sits a message's gap below the last row's padding"
        );
    }
}

/// The text an exchange's rows draw, every row mounted.
fn turn_texts(runtime: &Runtime) -> Vec<String> {
    texts(
        &mut runtime.find_turn_view_for_test(),
        iced::Size::new(900.0, 2000.0),
    )
}

/// A Claude `Bash` call as the adapter stores one.
fn bash(id: &str, description: &str, command: &str, output: &str) -> chat::Item {
    chat::Item {
        id: id.into(),
        role: chat::Role::Assistant,
        content: ItemContent::Command {
            label: description.into(),
            command: command.into(),
            working_directory: "/project".into(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: Some(3_000),
            output: output.into(),
        },
        started_at: Some(1_000),
        at: Some(4_000),
    }
}

/// The compound command from #3110 looked around the configuration
/// directory and then asked another device for its sessions. It is a
/// command, not "Listed live sessions"; the one invocation on its own is.
#[test]
fn a_compound_command_is_prepared_as_the_command_it_is() {
    let compound = "ls ~/.config/cagents/ 2>/dev/null; find ~/.config/cagents -maxdepth 2 -name '*.toml' 2>/dev/null; timeout 20 cagents --device fw16 --no-start sessions --json 2>&1 | head -50";
    let (runtime, _handle) = frame_cost::live_runtime(&[bash(
        "toolu_compound",
        "Check fw16 device availability in cagents",
        compound,
        "[]",
    )]);
    assert!(runtime.cache["toolu_compound"].coordination.is_none());
    let texts = turn_texts(&runtime);
    assert!(
        texts.iter().all(|text| !text.contains("live chats")),
        "{texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|text| text.starts_with("Ran ls ~/.config/cagents/")),
        "{texts:?}"
    );

    let (runtime, _handle) = frame_cost::live_runtime(&[bash(
        "toolu_sessions",
        "List fw16 sessions",
        "timeout 20 cagents --device fw16 --no-start sessions --json",
        "[]",
    )]);
    assert!(runtime.cache["toolu_sessions"].coordination.is_some());
    let texts = turn_texts(&runtime);
    assert!(
        texts.iter().any(|text| text.contains("live chats")),
        "{texts:?}"
    );
}

/// A group of one step draws that step once, whether groups open by
/// default or the reader opened this one: no header above it repeating its
/// title and icon (#3110). Two steps keep their summary strip.
#[test]
fn a_group_of_one_step_draws_the_step_alone() {
    let item = bash("toolu_lone", "", "cargo check --workspace", "");
    for open in [false, true] {
        let (mut runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&item));
        runtime.tool_groups_expanded = open;
        let texts = turn_texts(&runtime);
        let titles = texts
            .iter()
            .filter(|text| text.contains("cargo check --workspace"))
            .count();
        assert_eq!(titles, 1, "open={open}: {texts:?}");
    }
    let mut second = bash("toolu_second", "", "cargo test -q", "");
    second.started_at = Some(5_000);
    second.at = Some(6_000);
    let (runtime, _handle) = frame_cost::live_runtime(&[item, second]);
    let texts = turn_texts(&runtime);
    assert!(
        texts.iter().any(|text| text.starts_with("Ran 2 commands")),
        "{texts:?}"
    );
}

/// A lone step the reader opened stays open when a second step joins it:
/// the strip the two now share opens over it, and closing that step later
/// folds only the step. Closing a lone step returns its group to the
/// setting.
#[test]
fn a_group_opens_over_the_step_the_reader_opened_before_it_grew() {
    let first = bash("toolu_first", "", "cargo check --workspace", "Finished");
    let (runtime, handle) = frame_cost::live_runtime(std::slice::from_ref(&first));
    let target = runtime.target;
    let key = runtime.turns[0].key.clone();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    let toggle = |app: &mut Cagents| {
        drop(app.handle_chat_ui(Action::Toggle(target, "toolu_first".into())));
    };

    toggle(&mut app);
    toggle(&mut app);
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert!(!runtime.item_expanded("toolu_first"));
    assert_eq!(runtime.opened.get(&key), None);

    toggle(&mut app);
    let mut second = bash("toolu_second", "", "cargo test -q", "");
    second.started_at = Some(5_000);
    second.at = Some(6_000);
    let runtime = app.chat_runtime_mut(target).unwrap();
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.permission_mode = runtime.snapshot.permission_mode.clone();
    snapshot.generation += 1;
    snapshot.items.push(Arc::new(second));
    handle.publish_delta_snapshot_for_test(snapshot);
    runtime.refresh();
    preparation::drain_fixture(runtime);
    let turn = runtime.turns[0].clone();
    assert_eq!((turn.key.as_str(), turn.steps.len()), (key.as_str(), 2));
    assert!(runtime.group_open(&turn));
    let texts = turn_texts(runtime);
    // The first step's detail, with its output, is open.
    for shown in ["Ran 2 commands", "Output"] {
        assert!(
            texts.iter().any(|text| text.contains(shown)),
            "{shown}: {texts:?}"
        );
    }

    toggle(&mut app);
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert!(!runtime.item_expanded("toolu_first"));
    assert!(runtime.group_open(&runtime.turns[0]));
    let texts = turn_texts(runtime);
    assert!(texts.iter().all(|text| text != "Output"), "{texts:?}");
    assert!(
        texts.iter().any(|text| text.contains("cargo test -q")),
        "{texts:?}"
    );
}

/// A message the reader opened stays open when the next folds the two into
/// a group: the group opens over it. Its row, a menu and a tooltip say
/// how each went.
#[test]
fn a_run_of_messages_opens_over_the_message_the_reader_opened() {
    let send = |id: &str, to: &str, at: u64| chat::Item {
        id: id.into(),
        role: chat::Role::Assistant,
        content: ItemContent::Tool {
            name: "SendMessage".into(),
            input: serde_json::json!({"to": to, "message": "Main is green again."}).to_string(),
            output: String::new(),
            status: chat::ToolStatus::Succeeded,
        },
        started_at: None,
        at: Some(at),
    };
    let (runtime, handle) = frame_cost::live_runtime(&[send("toolu_m1", "docs-review", 1_000)]);
    let target = runtime.target;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    drop(app.handle_chat_ui(Action::Toggle(target, "toolu_m1".into())));

    let runtime = app.chat_runtime_mut(target).unwrap();
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.permission_mode = runtime.snapshot.permission_mode.clone();
    snapshot.generation += 1;
    snapshot
        .items
        .push(Arc::new(send("toolu_m2", "perf-audit", 2_000)));
    handle.publish_delta_snapshot_for_test(snapshot);
    runtime.refresh();
    preparation::drain_fixture(runtime);
    let turn = runtime
        .turns
        .iter()
        .find(|turn| turn.messages)
        .expect("the two messages fold into a group")
        .clone();
    assert_eq!(turn.steps.len(), 2);
    assert!(runtime.group_open(&turn));
    assert!(runtime.item_expanded("toolu_m1"));
    // The run's row, then both messages, the first with its detail open.
    let texts = turn_texts(runtime);
    // Each in one run of words, as any step's row; delivered, as a
    // finished step is, by the mark beside its time alone, and in words
    // where the opened message says how it went, its call folded beneath.
    assert_eq!(
        texts[..2],
        ["Messaged 2 agents: Main is green again.", "1s"],
        "{texts:?}"
    );
    let first = texts
        .iter()
        .position(|text| text == "Message to docs-review: Main is green again.");
    let went = texts.iter().position(|text| text == "Delivered");
    let detail = texts.iter().position(|text| text == "Tool call");
    let second = texts
        .iter()
        .position(|text| text == "Message to perf-audit: Main is green again.");
    assert!(
        texts.iter().all(|text| text != "Input"),
        "the call stays folded: {texts:?}"
    );
    assert!(
        first.is_some() && first < went && went < detail && detail < second,
        "{texts:?}"
    );
}

/// A coordinating step reads in the past tense, so one still running
/// without the spinner says it is working, as its group's strip did. The
/// spinner moves on to newer work once the agent writes again.
#[test]
fn a_lone_coordinating_step_still_running_says_so() {
    let mut item = bash("toolu_sessions", "", "cagents sessions", "");
    if let ItemContent::Command {
        status,
        exit_code,
        duration_ms,
        ..
    } = &mut item.content
    {
        *status = chat::ToolStatus::Running;
        *exit_code = None;
        *duration_ms = None;
    }
    item.at = None;
    let later = chat::Item {
        id: "later".into(),
        role: chat::Role::Assistant,
        at: Some(5_000),
        started_at: Some(5_000),
        content: ItemContent::Text {
            text: "Meanwhile, the build.".into(),
            thinking: false,
            phase: chat::Phase::Commentary,
        },
    };
    let (mut runtime, handle) = frame_cost::live_runtime(&[item, later]);
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.permission_mode = runtime.snapshot.permission_mode.clone();
    snapshot.generation += 1;
    snapshot.busy = true;
    handle.publish_delta_snapshot_for_test(snapshot);
    runtime.refresh();
    preparation::drain_fixture(&mut runtime);
    assert!(runtime.cache["toolu_sessions"].coordination.is_some());
    assert_eq!(
        runtime.strip_status(&runtime.turns[0]),
        Some(disclosure::Status::Working)
    );
    let texts = turn_texts(&runtime);
    assert!(
        texts
            .iter()
            .any(|text| text.contains("live chats") && !text.contains("· working")),
        "{texts:?}"
    );
}

/// A draft names the reasoning level only where its chosen model offers it:
/// Muse's muse-wonder-1.0 offers none, so a level kept from muse-spark-1.2
/// is not shown beside it (#3380).
#[test]
fn draft_label_names_only_a_reasoning_level_the_chosen_model_offers() {
    let (mut runtime, _handle) = furnished_runtime();
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.active_model = None;
    snapshot.models = vec![
        chat::Model {
            reasoning: vec!["xhigh".into()],
            ..model("muse-spark-1.2", "muse-spark-1.2")
        },
        model("muse-wonder-1.0", "muse-wonder-1.0"),
    ];
    snapshot.reasoning = Some("xhigh".into());
    let label = |snapshot: &chat::Snapshot, id: &'static str, provider| {
        footer_model_label(
            snapshot,
            ChosenModel {
                id: Some(id),
                reasoning: snapshot.reasoning.as_deref(),
            },
            true,
            provider,
            FooterFit::Wide,
            None,
            None,
        )
        .into_owned()
    };
    assert_eq!(
        label(snapshot, "muse-spark-1.2", Provider::Muse),
        "muse-spark-1.2 · Extra high"
    );
    assert_eq!(
        label(snapshot, "muse-wonder-1.0", Provider::Muse),
        "muse-wonder-1.0"
    );
    // A level the model's list leaves out is not its level either.
    snapshot.models[0].reasoning = vec!["low".into()];
    assert_eq!(
        label(snapshot, "muse-spark-1.2", Provider::Muse),
        "muse-spark-1.2"
    );
    // Claude and Codex catalogs can leave a model's levels unlisted.
    assert_eq!(
        label(snapshot, "muse-wonder-1.0", Provider::Claude),
        "muse-wonder-1.0 · Extra high"
    );
}

#[test]
fn a_spend_below_one_cent_never_reads_as_free() {
    assert_eq!(dollars(0), "$0.00");
    assert_eq!(dollars(1_200), "<$0.01");
    assert_eq!(dollars(9_999), "<$0.01");
    assert_eq!(dollars(10_000), "$0.01");
    assert_eq!(dollars(1_234_567), "$1.23");
}

/// 262k tokens of a 1M window that compacts at 300k is most of the way to
/// compaction, and the meter says so in whichever terms the reader chose.
#[test]
fn the_context_meter_measures_against_auto_compaction_in_the_chosen_terms() {
    use crate::settings::AccountUsageDisplay::{Left, Used};
    let usage = crate::chat::Usage {
        context_tokens: 262_000,
        context_limit: 1_000_000,
        compact_limit: Some(300_000),
        input_tokens: 1_500,
        output_tokens: 950,
        ..Default::default()
    };
    let left = ContextMeter::of(&usage, Left).unwrap();
    assert_eq!(left.figure, "13% left");
    assert!(
        (left.fraction - 38.0 / 300.0).abs() < 1e-4,
        "{}",
        left.fraction
    );
    assert_eq!(
        left.detail,
        "13% left before auto-compact · 262k of 300k tokens (1M window) · 1.5k in · 950 out"
    );
    let used = ContextMeter::of(&usage, Used).unwrap();
    assert_eq!(used.figure, "87% used");
    assert!((used.fraction - 262.0 / 300.0).abs() < 1e-4);
    assert!(
        used.detail
            .starts_with("87% of the way to auto-compact · 262k of 300k tokens (1M window)")
    );

    // At the edges a figure never claims the budget untouched or spent
    // while it is neither, and counts near a million read as one.
    let edge = |context_tokens| crate::chat::Usage {
        context_tokens,
        context_limit: 1_000_000,
        ..Default::default()
    };
    assert_eq!(
        ContextMeter::of(&edge(999_000), Left).unwrap().figure,
        "1% left"
    );
    assert_eq!(
        ContextMeter::of(&edge(999_000), Used).unwrap().figure,
        "99% used"
    );
    assert_eq!(
        ContextMeter::of(&edge(1_000), Left).unwrap().figure,
        "99% left"
    );
    assert_eq!(
        ContextMeter::of(&edge(1_000), Used).unwrap().figure,
        "1% used"
    );
    assert_eq!(ContextMeter::of(&edge(0), Used).unwrap().figure, "0% used");
    assert_eq!(
        ContextMeter::of(&edge(1_000_000), Left).unwrap().figure,
        "0% left"
    );
    assert_eq!(token_count(999_600), "1M");
    assert_eq!(token_count(999_400), "999k");
}

/// With auto-compaction off, or at the model's own window, the whole window
/// is the budget and the meter does not speak of compaction.
#[test]
fn the_context_meter_falls_back_to_the_whole_window() {
    use crate::settings::AccountUsageDisplay::{Left, Used};
    for compact_limit in [None, Some(1_000_000)] {
        let usage = crate::chat::Usage {
            context_tokens: 262_000,
            context_limit: 1_000_000,
            compact_limit,
            ..Default::default()
        };
        let used = ContextMeter::of(&usage, Used).unwrap();
        assert_eq!(used.figure, "26% used");
        assert!(
            used.detail
                .starts_with("26% of context used · 262k of 1M tokens")
        );
        assert!(!used.detail.contains("auto-compact"));
        assert_eq!(ContextMeter::of(&usage, Left).unwrap().figure, "74% left");
    }
    // Before a turn names the model's window, the compaction point alone.
    let early = crate::chat::Usage {
        context_tokens: 14_000,
        compact_limit: Some(300_000),
        ..Default::default()
    };
    assert!(
        ContextMeter::of(&early, Left)
            .unwrap()
            .detail
            .starts_with("95% left before auto-compact · 14k of 300k tokens · ")
    );
    assert_eq!(ContextMeter::of(&crate::chat::Usage::default(), Left), None);
}

#[test]
fn context_meter_tones_warn_and_escalate_in_both_used_and_left_modes() {
    use crate::settings::AccountUsageDisplay::{Left, Used};

    let at = |tokens| crate::chat::Usage {
        context_tokens: tokens,
        context_limit: 100_000,
        ..Default::default()
    };

    for display in [Used, Left] {
        // Healthy context stays neutral (accent ring, no warning tone).
        let healthy = ContextMeter::of(&at(75_000), display).unwrap();
        assert_eq!(healthy.tone, ContextTone::Normal, "{display:?} at 75%");
        assert!(healthy.tone.ring_tone().is_none());

        // Past BUDGET_WARNING (75% used / <25% left) takes the warning tone.
        let warning = ContextMeter::of(&at(80_000), display).unwrap();
        assert_eq!(warning.tone, ContextTone::Warning, "{display:?} at 80%");
        assert!(warning.tone.ring_tone().is_some());

        let edge_warning = ContextMeter::of(&at(90_000), display).unwrap();
        assert_eq!(
            edge_warning.tone,
            ContextTone::Warning,
            "{display:?} at 90%"
        );

        // Past BUDGET_CRITICAL (90% used / <10% left) takes the destructive tone.
        let critical = ContextMeter::of(&at(95_000), display).unwrap();
        assert_eq!(critical.tone, ContextTone::Critical, "{display:?} at 95%");
        let theme = cosmic::Theme::dark();
        assert_eq!(
            critical.tone.ring_tone().unwrap().resolve(&theme),
            design::destructive_color(&theme)
        );
        assert_eq!(
            warning.tone.ring_tone().unwrap().resolve(&theme),
            design::warning_color(&theme)
        );
    }

    // Ring fill still matches the displayed label in each mode.
    let near_full_used = ContextMeter::of(&at(95_000), Used).unwrap();
    assert_eq!(near_full_used.figure, "95% used");
    assert!((near_full_used.fraction - 0.95).abs() < 1e-4);
    let near_full_left = ContextMeter::of(&at(95_000), Left).unwrap();
    assert_eq!(near_full_left.figure, "5% left");
    assert!((near_full_left.fraction - 0.05).abs() < 1e-4);
}

#[test]
fn fork_chat_popover_bounds_many_branch_points_in_scrollable_menu_rows() {
    use iced::advanced::{Layout, mouse};

    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    runtime.session.launch.provider = Provider::Codex;
    runtime.composer_actions = true;
    runtime.branch_picker = true;
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.ready = true;
    snapshot.capabilities.branch = true;
    snapshot.branch_points = (0..128)
        .map(|i| chat::BranchPoint {
            id: format!("turn-{i}"),
            label: format!("Turn {i}: refactor step"),
        })
        .collect();

    let (_, popup) = runtime
        .composer_actions(false, false)
        .expect("composer actions available");
    let mut popup = popup.expect("fork picker popup open");
    let renderer = crate::app::tests::headless_renderer();
    let viewport = iced::Rectangle::with_size(iced::Size::new(600.0, 900.0));
    let (mut tree, node) = laid_out(&mut popup, &renderer, viewport.size());
    // With 128 branch points, the popover stays bounded by COMPOSER_MENU_CEILING
    // plus its compact header and Back button instead of overflowing off-screen.
    assert!(
        node.size().height <= COMPOSER_MENU_CEILING + 180.0,
        "fork popover must stay bounded with 128 branch points: {:?}",
        node.size()
    );
    let accessible =
        popup
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    let back = button_bounds(&accessible, "Back").expect("Back button visible");
    assert!(
        back.y1 <= f64::from(node.size().height) + 1.0,
        "Back button stays visible below the scroll area: {back:?} vs {:?}",
        node.size()
    );
    let first = a11y_nodes(&accessible)
        .map(iced_accessibility::A11yNode::node)
        .find(|node| {
            node.role() == iced_accessibility::accesskit::Role::ListBoxOption
                && node.label() == Some("Turn 0: refactor step")
        })
        .and_then(|node| node.bounds())
        .expect("first branch point reachable");
    let mut messages = vec![];
    click(
        &mut popup,
        &mut tree,
        Layout::new(&node),
        &renderer,
        mouse::Cursor::Available(centre(first)),
        &viewport,
        &mut messages,
    );
    assert!(
        matches!(
            messages.as_slice(),
            [Message::ChatUi(Action::Command(
                target,
                Command::Branch { id: Some(id) }
            ))] if *target == runtime.target && id == "turn-0"
        ),
        "clicking a fork row dispatches Command::Branch: {messages:?}"
    );
}

#[test]
fn composer_note_tones_keep_progress_and_info_calm() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let renderer = crate::app::tests::headless_renderer();
    let size = iced::Size::new(520.0, 120.0);

    // Routine progress notes take Progress tone instead of Warning.
    runtime.copy_is_asked(true);
    runtime.note_while(
        composer_note::Cause::StartingEdited,
        "Starting a new chat from before this message…",
    );
    assert_eq!(
        runtime.composer_note_tone(),
        composer_note::NoteTone::Progress
    );
    let mut progress_view = runtime.composer_note_view(None, true).unwrap();
    let _ = laid_out(&mut progress_view, &renderer, size);
    drop(progress_view);
    runtime.copy_asked = None;

    // Stopping info note takes Info tone instead of Warning.
    {
        let snapshot = Arc::make_mut(&mut runtime.snapshot);
        snapshot.busy = true;
        snapshot.detail = chat::TURN_STOPPING.into();
    }
    runtime.note_while(
        composer_note::Cause::Stopping,
        "Claude Code is already stopping this turn.",
    );
    assert_eq!(runtime.composer_note_tone(), composer_note::NoteTone::Info);
    let mut info_view = runtime.composer_note_view(None, true).unwrap();
    let _ = laid_out(&mut info_view, &renderer, size);
    drop(info_view);
    {
        let snapshot = Arc::make_mut(&mut runtime.snapshot);
        snapshot.busy = false;
        snapshot.detail.clear();
    }

    // New-chat fallback defaults (Standing::Replaced with a fallback) take Info.
    runtime.clear_composer_notes();
    runtime.snapshot = Arc::new(Snapshot::default());
    runtime.connection = Connection::Draft;
    runtime.note_replaced(vec![crate::new_agents::Replaced::Model {
        provider: Provider::Codex,
        chosen: "gpt-5.2".into(),
        used: Some("GPT-5.5".into()),
    }]);
    assert_eq!(runtime.composer_note_tone(), composer_note::NoteTone::Info);

    // A blocking replacement (Permission with used: None) still warns.
    runtime.note_replaced(vec![crate::new_agents::Replaced::Permission {
        provider: Provider::Claude,
        chosen: "bypassPermissions".into(),
        used: None,
    }]);
    assert_eq!(
        runtime.composer_note_tone(),
        composer_note::NoteTone::Warning
    );

    // Genuine attempt refusals stay Warning.
    runtime.note_attempt("Codex can attach only images");
    assert_eq!(
        runtime.composer_note_tone(),
        composer_note::NoteTone::Warning
    );
}

/// A message held for the reader after a stop or a refusal is marked apart
/// from one waiting for the turn to end, on the row and not only on hover.
#[test]
fn a_held_queue_row_has_its_own_glyph() {
    let glyph = |timing: QueueTiming| timing.mark().0;
    let timings = [
        QueueTiming::NextStep,
        QueueTiming::NextTurn,
        QueueTiming::Held,
        QueueTiming::Unconfirmed(commands::Standing::Unknown(false)),
    ];
    for (index, timing) in timings.iter().enumerate() {
        for other in &timings[index + 1..] {
            assert_ne!(glyph(*timing), glyph(*other), "{timing:?} and {other:?}");
        }
    }
    assert_eq!(glyph(QueueTiming::Held), Some(Icon::AgentWaiting));
    assert_eq!(glyph(QueueTiming::Leaving), None);
    assert!(
        glyph(QueueTiming::Overdue).is_some(),
        "it no longer spins as on its way"
    );
}

/// While a Send now is under way, each queued row says when its message
/// goes as the heading does, including waits on provider-reported compaction.
#[test]
fn queued_rows_follow_a_send_now_under_way() {
    use chat::QueueDelivery::{NextStep, NextTurn, WithAgent};
    use chat::SendNow::{Declined, Delivering, Requested, Stopped};
    let timing = |delivery, recalling, held, send_now, compacting| {
        QueueTiming::of_provider_message(delivery, recalling, held, send_now, compacting, None)
    };
    for delivery in [NextStep, NextTurn] {
        assert_eq!(
            timing(delivery, false, false, Some(Delivering), false),
            QueueTiming::NextStep
        );
        for state in [Requested, Stopped] {
            assert_eq!(
                timing(delivery, false, false, Some(state), false),
                QueueTiming::Leaving
            );
        }
        // Whatever Send now got to, the compacting turn takes nothing yet.
        for state in [Requested, Delivering, Stopped] {
            assert_eq!(
                timing(delivery, false, false, Some(state), true),
                QueueTiming::AfterCompaction
            );
        }
        // One on its way back says so whatever Send now does.
        assert_eq!(
            timing(delivery, true, false, Some(Delivering), true),
            QueueTiming::Returning
        );
    }
    // Declined, or none asked for, leaves each as it was queued, except
    // that the next step waits for a compaction.
    for send_now in [None, Some(Declined)] {
        assert_eq!(
            timing(NextTurn, false, false, send_now, false),
            QueueTiming::NextTurn
        );
        assert_eq!(
            timing(NextTurn, false, false, send_now, true),
            QueueTiming::NextTurn
        );
        assert_eq!(
            timing(NextStep, false, false, send_now, false),
            QueueTiming::NextStep
        );
        assert_eq!(
            timing(NextStep, false, false, send_now, true),
            QueueTiming::AfterCompaction
        );
        assert_eq!(
            timing(NextTurn, false, true, send_now, false),
            QueueTiming::Held
        );
    }
    // What the agent already has stays immutable even during Send now or a stop,
    // while rendering under the unified "Next step" timing label.
    assert_eq!(
        timing(WithAgent, false, false, Some(Delivering), true),
        QueueTiming::WithAgent
    );
    assert_eq!(QueueTiming::WithAgent.words(), "Next step");
    // A stop decides what happens to the rest, whatever else is under way.
    for after_stop in [QueueTiming::AfterStop, QueueTiming::HeldByStop] {
        let stopping = |delivery, recalling| {
            QueueTiming::of_provider_message(
                delivery,
                recalling,
                false,
                Some(Delivering),
                true,
                Some(after_stop),
            )
        };
        assert_eq!(stopping(NextStep, false), after_stop);
        assert_eq!(stopping(NextTurn, false), after_stop);
        assert_eq!(stopping(NextTurn, true), QueueTiming::Returning);
        assert_eq!(stopping(WithAgent, false), QueueTiming::WithAgent);
    }
}

/// While a Send now is under way, which a compaction can make last minutes,
/// the message's row says how it stands in place of the control, and why on
/// hover. All of it comes from the snapshot, so a pane attached again
/// mid-compaction reads the same.
#[test]
fn a_send_now_under_way_says_how_it_stands() {
    use crate::terminal_ipc::{COMPACTION_STATUS, decoding_from, encoding_for};
    use iced::advanced::{Layout, mouse};

    let snapshot = Snapshot {
        capabilities: chat::Capabilities {
            send_queued_now: true,
            ..chat::Capabilities::default()
        },
        queued_messages: vec![chat::QueuedMessage::new("a".into(), "First".into())],
        busy: true,
        detail: "Claude is compacting the chat".into(),
        send_now: Some(chat::SendNow::Delivering),
        compacting: true,
        ..Snapshot::default()
    };
    let older = COMPACTION_STATUS - 1;
    let wire = encoding_for(older, || postcard::to_stdvec(&snapshot)).unwrap();
    let fallback = decoding_from(older, || postcard::from_bytes(&wire)).unwrap();
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    runtime.snapshot = Arc::new(fallback);
    let reason = "It goes in at Claude Code's next step, which can wait for work already under \
                  way, such as compacting the chat.";
    let renderer = crate::app::tests::headless_renderer();
    let size = iced::Size::new(900.0, 400.0);
    let labels = |runtime: &Runtime| -> Vec<String> {
        let mut element = runtime.queue_view(false, true, 900.0).unwrap();
        let (tree, node) = laid_out(&mut element, &renderer, size);
        let accessible =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        a11y_nodes(&accessible)
            .filter_map(|node| node.node().label().map(str::to_owned))
            .collect()
    };
    let shown = labels(&runtime);
    assert!(
        shown.contains(&format!("Goes in at Claude Code's next step. {reason}")),
        "{shown:?}"
    );
    assert!(
        !shown.iter().any(|label| label.starts_with("Send")),
        "nothing to press while it is under way: {shown:?}"
    );

    // The text above alone (as from an older daemon) keeps the existing
    // queue wording. A typed compaction lets the queue explain the wait.
    runtime.snapshot = Arc::new(snapshot);
    for state in [
        chat::SendNow::Requested,
        chat::SendNow::Delivering,
        chat::SendNow::Stopped,
    ] {
        Arc::make_mut(&mut runtime.snapshot).send_now = Some(state);
        assert_eq!(
            runtime.queue_title(1),
            "Queued · 1 · waiting for compaction"
        );
    }
    let shown = labels(&runtime);
    assert!(
        shown.contains(
            &"Waiting for compaction. It waits for Claude Code to finish compacting the chat."
                .to_owned()
        ),
        "{shown:?}"
    );

    Arc::make_mut(&mut runtime.snapshot).send_now = Some(chat::SendNow::Delivering);
    runtime.disconnected = true;
    assert_eq!(
        runtime.queue_title(1),
        "Queued · 1 · goes in at Claude Code's next step"
    );
    runtime.disconnected = false;

    // A stop under way says that instead: the turn takes nothing more.
    Arc::make_mut(&mut runtime.snapshot).detail = chat::TURN_STOPPING.into();
    assert_eq!(runtime.queue_title(1), "Queued · 1 · goes after the stop");

    // Once the compaction is over, the heading is as before.
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.detail = "Claude is working".into();
    snapshot.compacting = false;
    snapshot.send_now = Some(chat::SendNow::Delivering);
    assert_eq!(
        runtime.queue_title(1),
        "Queued · 1 · goes in at Claude Code's next step"
    );
}

/// What the queue draws at `width`: its height, and the names of what it
/// shows and offers.
pub(in crate::app::chat_ui) fn queue_shown(runtime: &Runtime, width: f32) -> (f32, Vec<String>) {
    let renderer = crate::app::tests::headless_renderer();
    let mut element = runtime.queue_view(false, true, width).unwrap();
    let (tree, node) = laid_out(&mut element, &renderer, iced::Size::new(width, 400.0));
    let accessible = element.as_widget().a11y_nodes(
        iced::advanced::Layout::new(&node),
        &tree,
        iced::mouse::Cursor::Unavailable,
    );
    let names = a11y_nodes(&accessible)
        .filter_map(|node| node.node().label().map(str::to_owned))
        .collect();
    (node.size().height, names)
}

/// One waiting message is one line with no heading over it: when it goes,
/// the message, and what can be done with it, at every width. Copying it is
/// in its menu, and a control only where the row holds no other to press.
#[test]
fn a_single_queued_message_is_one_line() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.busy = true;
    snapshot.capabilities.queue_remove = true;
    snapshot.capabilities.send_queued_now = true;
    let mut message = chat::QueuedMessage::new("a".into(), "Check the build\n".repeat(30));
    message.delivery = chat::QueueDelivery::NextTurn;
    snapshot.queued_messages = vec![message];
    // Folding hides nothing while there is nothing to fold.
    runtime.queue_collapsed = true;
    for width in [320.0, 900.0] {
        let (height, names) = queue_shown(&runtime, width);
        assert!(
            height <= design::ROW_HEIGHT + 2.0 * step::GAP_XS + design::BORDER_WIDTH,
            "{height} at {width}"
        );
        for expected in [
            "Next turn. Sent when this turn ends",
            "Take back to edit",
            "Remove from the queue",
            "Send the queued message now",
        ] {
            assert!(
                names.iter().any(|name| name == expected),
                "{expected} at {width} in {names:?}"
            );
        }
        for absent in ["Hide the queue", "Show the queue", "Copy queued message"] {
            assert!(!names.iter().any(|name| name == absent), "{names:?}");
        }
    }
    Arc::make_mut(&mut runtime.snapshot).queued_messages[0].delivery =
        chat::QueueDelivery::WithAgent;
    let (_, names) = queue_shown(&runtime, 900.0);
    assert!(
        names.iter().any(|name| name == "Copy queued message"),
        "the keyboard still reaches a non-removable message's copy: {names:?}"
    );
    for absent in [
        "Take back to edit",
        "Remove from the queue",
        "Send next, ahead of the rest",
    ] {
        assert!(
            !names.iter().any(|name| name == absent),
            "non-removable WithAgent message must hide {absent}: {names:?}"
        );
    }
}

/// While a turn is being stopped, a queued message says what follows the
/// stop: it waits for the reader, or, once they have written since, it goes.
#[test]
fn a_queued_message_says_what_follows_a_stop() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.busy = true;
    snapshot.detail = chat::TURN_STOPPING.into();
    snapshot.capabilities.queue = true;
    let mut message = chat::QueuedMessage::new("a".into(), "Check the build".into());
    message.delivery = chat::QueueDelivery::NextTurn;
    snapshot.queued_messages = vec![message];
    for (holds, says, title) in [
        (
            true,
            "Waits for you after the stop. Goes with your next message, even one you write \
             now, or with Send now once this turn has stopped",
            "Queued · 1 · waits for you after the stop",
        ),
        (
            false,
            "Goes after the stop. Sent once this turn has stopped",
            "Queued · 1 · goes after the stop",
        ),
    ] {
        Arc::make_mut(&mut runtime.snapshot)
            .capabilities
            .queue_holds = holds;
        assert_eq!(runtime.queue_title(1), title);
        for width in [320.0, 900.0] {
            let (_, names) = queue_shown(&runtime, width);
            assert!(names.iter().any(|name| name == says), "{names:?}");
            assert!(
                !names.iter().any(|name| name.contains("Next turn")),
                "{names:?}"
            );
        }
    }
}

/// A waiting message shows its own words, with a mark for the lines it
/// quotes. One of quotes alone has them for its title.
#[test]
fn a_queued_message_marks_the_lines_it_quotes() {
    const QUOTE: &str = "About src/a.rs:3, in the staged changes:\n\n```rs\nlet a = 1;\n```\n\n";
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.busy = true;
    snapshot.capabilities.queue_remove = true;
    let mut message = chat::QueuedMessage::new("a".into(), format!("{QUOTE}Why one?"));
    message.delivery = chat::QueueDelivery::NextTurn;
    snapshot.queued_messages = vec![message];
    let quoted = "Next turn. Sent when this turn ends. Quotes src/a.rs, line 3, staged";
    let (_, names) = queue_shown(&runtime, 900.0);
    assert!(names.iter().any(|name| name == quoted), "{names:?}");

    Arc::make_mut(&mut runtime.snapshot).queued_messages[0].text = QUOTE.into();
    let (_, names) = queue_shown(&runtime, 900.0);
    assert!(
        !names.iter().any(|name| name.contains("Quotes")),
        "{names:?}"
    );
}

/// The mark for a message's files gives way to the row's controls, so what
/// the row says first names them. A message of files alone has them for its
/// title.
#[test]
fn a_queued_message_names_its_files_beside_its_controls() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.busy = true;
    snapshot.capabilities.queue_remove = true;
    let mut message = chat::QueuedMessage::new("a".into(), "Check the build".into());
    message.delivery = chat::QueueDelivery::NextTurn;
    message.attachments = vec![chat::Attachment::file("/work/build.log")];
    snapshot.queued_messages = vec![message];
    let says = |runtime: &Runtime, expected: &str| {
        let (_, names) = queue_shown(runtime, 900.0);
        assert!(
            names.iter().any(|name| name == "Remove from the queue"),
            "{names:?}"
        );
        assert!(names.iter().any(|name| name == expected), "{names:?}");
    };
    says(
        &runtime,
        "Next turn. Sent when this turn ends. With 1 file: build.log",
    );

    let message = &mut Arc::make_mut(&mut runtime.snapshot).queued_messages[0];
    message
        .attachments
        .push(chat::Attachment::file("/work/notes.txt"));
    says(
        &runtime,
        "Next turn. Sent when this turn ends. With 2 files: build.log, notes.txt",
    );

    Arc::make_mut(&mut runtime.snapshot).queued_messages[0]
        .text
        .clear();
    says(&runtime, "Next turn. Sent when this turn ends");
}

fn waiting_on(
    entries: impl IntoIterator<Item = (Option<Sender>, &'static str)>,
) -> waiting_work::Waiting {
    waiting_work::Waiting::of(
        entries
            .into_iter()
            .map(|(from, text)| waiting_work::tests::entry(from, text))
            .collect(),
    )
}

fn lead() -> Option<Sender> {
    Some(Sender::Chat {
        title: Some("Lead".into()),
    })
}

/// What another agent queued is a line of the queue which says whose it is
/// and what it waits for. The person can drop it, not change it.
#[test]
fn what_others_sent_names_its_sender_and_can_only_be_removed() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    assert!(runtime.queue_is_empty());
    runtime.waiting_work = waiting_on([(lead(), "Check the build")]);
    assert!(!runtime.queue_is_empty());
    let size = iced::Size::new(900.0, 400.0);
    let says = |runtime: &Runtime, expected: &str| {
        let shown = texts(&mut runtime.queue_view(false, true, 900.0).unwrap(), size);
        assert!(
            shown.iter().any(|text| text == "Lead: Check the build"),
            "{shown:?}"
        );
        let (_, names) = queue_shown(runtime, 900.0);
        assert!(
            names.iter().any(|name| name.starts_with(expected)),
            "{expected} in {names:?}"
        );
        for (control, there) in [
            ("Remove from the queue", true),
            ("Take back to edit", false),
            ("Send now", false),
        ] {
            assert_eq!(names.iter().any(|name| name == control), there, "{names:?}");
        }
    };
    says(&runtime, "Sending…");
    Arc::make_mut(&mut runtime.snapshot).busy = true;
    says(&runtime, "Next turn");
    runtime.update_holds = true;
    says(&runtime, "After the update");
    runtime.update_holds = false;
    Arc::make_mut(&mut runtime.snapshot).detail = chat::TURN_STOPPING.into();
    says(&runtime, "Goes after the stop");
    for (waits, expected) in [
        (For::Usage, "Waiting for usage"),
        (For::Access, "Waiting. The agent can't take work now"),
        (For::Slot, "Waiting for an agent slot"),
        (For::Newer, "Waiting for a cagents update"),
    ] {
        runtime.waiting_work = waiting_work::Waiting::of(vec![crate::chat::waiting_work::Entry {
            waits,
            ..waiting_work::tests::entry(lead(), "Check the build")
        }]);
        says(&runtime, expected);
    }
}

/// A message lets the reader's own waiting messages go first, for as long as
/// they wait, and says so. A prompt goes by itself.
#[test]
fn what_others_sent_says_when_it_goes_after_the_readers() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.capabilities.queue_holds = true;
    let mut message = chat::QueuedMessage::new("a".into(), "Mine".into());
    message.delivery = chat::QueueDelivery::NextTurn;
    snapshot.queued_messages = vec![message];
    let after = |after_person| {
        waiting_work::Waiting::of(vec![crate::chat::waiting_work::Entry {
            after_person,
            ..waiting_work::tests::entry(lead(), "Check the build")
        }])
    };
    let says = |runtime: &Runtime, expected: &str| {
        let (_, names) = queue_shown(runtime, 900.0);
        names.iter().any(|name| name.starts_with(expected))
    };
    runtime.waiting_work = after(true);
    assert!(says(&runtime, "Waiting for you"));
    assert!(says(&runtime, "After your messages"));
    assert!(!says(&runtime, "Sending…"));
    runtime.waiting_work = after(false);
    assert!(says(&runtime, "Sending…"));
    assert!(!says(&runtime, "After your messages"));
    // Still true while a turn runs, or is stopped from elsewhere.
    runtime.waiting_work = after(true);
    Arc::make_mut(&mut runtime.snapshot).busy = true;
    assert!(says(&runtime, "After your messages"));
    Arc::make_mut(&mut runtime.snapshot).detail = chat::TURN_STOPPING.into();
    assert!(says(&runtime, "After your messages"));
    // With none of the reader's left, it goes.
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.busy = false;
    snapshot.detail.clear();
    snapshot.queued_messages.clear();
    assert!(says(&runtime, "Sending…"));
}

/// Taking everything back brings the person's own messages alone.
#[test]
fn what_others_sent_never_returns_to_the_composer() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.busy = true;
    snapshot.capabilities.queue_remove = true;
    runtime.waiting_work = waiting_on([(lead(), "Check the build")]);
    assert!(!runtime.can_take_back_all());
    assert_eq!(runtime.send_now_count(), 0);
}

/// The heading counts every message, but what it says of when they go, and the
/// numbers under it, are of the person's own. The others each say when.
#[test]
fn a_heading_over_mixed_senders_speaks_only_of_ones_own() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.busy = true;
    snapshot.capabilities.queue_remove = true;
    snapshot.capabilities.send_queued_now = true;
    snapshot.queued_messages = vec![chat::QueuedMessage::new("a".into(), "Mine".into())];
    runtime.waiting_work = waiting_on([(lead(), "First"), (Some(Sender::Cagents), "Second")]);
    let size = iced::Size::new(900.0, 400.0);
    let shown =
        |runtime: &Runtime| texts(&mut runtime.queue_view(false, true, 900.0).unwrap(), size);
    let lines = shown(&runtime);
    for expected in [
        "3 queued",
        "Mine",
        "Lead: First",
        "cagents: Second",
        "Send 1 now",
    ] {
        assert!(
            lines.iter().any(|text| text == expected),
            "{expected} in {lines:?}"
        );
    }
    assert!(!lines.iter().any(|text| text == "1"), "{lines:?}");
    Arc::make_mut(&mut runtime.snapshot)
        .queued_messages
        .push(chat::QueuedMessage::new("b".into(), "Mine too".into()));
    let lines = shown(&runtime);
    for (place, there) in [("1", true), ("2", true), ("3", false)] {
        assert_eq!(
            lines.iter().any(|text| text == place),
            there,
            "{place} in {lines:?}"
        );
    }
}

#[test]
fn stop_says_that_what_others_sent_stays() {
    const STAYS: &str = "What others sent stays queued.";
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.busy = true;
    snapshot.capabilities.queue_remove = true;
    let stop = |runtime: &Runtime| {
        described(runtime)
            .into_iter()
            .find(|(label, _)| label.starts_with("Stop the turn"))
            .expect("Stop")
            .1
    };
    runtime.waiting_work = waiting_on([(lead(), "Check the build")]);
    let says = stop(&runtime);
    assert!(says.ends_with(STAYS), "{says}");
    assert!(!says.contains("return to the composer"), "{says}");
    Arc::make_mut(&mut runtime.snapshot).queued_messages =
        vec![chat::QueuedMessage::new("a".into(), "Mine".into())];
    let says = stop(&runtime);
    assert!(
        says.contains("Your queued messages return to the composer.") && says.ends_with(STAYS),
        "{says}"
    );
    // A stop withdraws what cagents itself wrote.
    runtime.waiting_work = waiting_on([(Some(Sender::Cagents), "Merged")]);
    let says = stop(&runtime);
    assert!(!says.contains(STAYS), "{says}");
}

/// Rows are numbered only while every message goes the same way, so a number
/// is always a place in the order they go.
#[test]
fn queued_messages_are_numbered_only_in_the_order_they_go() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.capabilities.send_queued_now = true;
    snapshot.busy = true;
    snapshot.queued_messages = ["First", "Second"]
        .map(|text| {
            let mut message = chat::QueuedMessage::new(text.into(), text.into());
            message.delivery = chat::QueueDelivery::NextTurn;
            message
        })
        .into();
    let size = iced::Size::new(900.0, 400.0);
    let numbered = |runtime: &Runtime| {
        let shown = texts(&mut runtime.queue_view(false, true, 900.0).unwrap(), size);
        ["1", "2"].map(|place| shown.iter().any(|text| text == place))
    };
    assert_eq!(numbered(&runtime), [true, true]);
    let says_when = |runtime: &Runtime| {
        let (_, names) = queue_shown(runtime, 900.0);
        names.iter().any(|name| name.contains("Next turn"))
    };
    assert!(says_when(&runtime));
    Arc::make_mut(&mut runtime.snapshot).send_now = Some(chat::SendNow::Requested);
    assert!(
        !says_when(&runtime),
        "the heading says they are being sent now"
    );
    Arc::make_mut(&mut runtime.snapshot).send_now = None;
    Arc::make_mut(&mut runtime.snapshot).queued_messages[1].delivery =
        chat::QueueDelivery::NextStep;
    assert_eq!(numbered(&runtime), [false, false]);
    let (_, names) = queue_shown(&runtime, 900.0);
    for expected in ["Next turn. ", "Next step. "] {
        assert!(
            names.iter().any(|name| name.starts_with(expected)),
            "{expected} in {names:?}"
        );
    }
}

/// A waiting message shows its images rather than counting them, and doesn't
/// also spell out their references ahead of its words. Other files, and
/// images past the first few, are still counted.
#[test]
fn a_queued_messages_images_are_shown_ahead_of_its_words() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let image = |number: u64| Attachment {
        path: format!("/work/{number}.png").into(),
        reference: Some(chat::ImageReference {
            id: uuid::Uuid::new_v4(),
            device: uuid::Uuid::new_v4(),
            number,
            name: "Pasted image".into(),
            sha256: "a".repeat(64),
            extension: "png".into(),
        }),
    };
    let size = iced::Size::new(900.0, 400.0);
    let mut shown = |text: &str, attachments: Vec<Attachment>| {
        let snapshot = Arc::make_mut(&mut runtime.snapshot);
        snapshot.busy = true;
        let mut message = chat::QueuedMessage::new(text.into(), text.into());
        message.delivery = chat::QueueDelivery::NextTurn;
        message.attachments = attachments;
        snapshot.queued_messages = vec![message];
        runtime.preview_queue();
        let previews = runtime.thumbnails.subscriptions(runtime.target, None).len();
        let texts = texts(&mut runtime.queue_view(false, true, 900.0).unwrap(), size);
        (previews, texts)
    };
    let (previews, texts) = shown(
        "[Image 1] [Image 2] like [Image 1]",
        vec![image(1), image(2)],
    );
    assert_eq!(previews, 2);
    assert!(
        texts.iter().any(|text| text == "like [Image 1]"),
        "{texts:?}"
    );
    assert!(queue_row_files(&[image(1), image(2)]).is_empty());

    let mut five: Vec<_> = (3..7).map(image).collect();
    five.push(Attachment::file("/work/notes.txt"));
    assert_eq!(
        queue_row_files(&five).len(),
        2,
        "the fourth image and the notes"
    );

    let (_, texts) = shown("[Image 7]", vec![image(7)]);
    assert!(texts.iter().any(|text| text == "[Image 7]"), "{texts:?}");
}

/// A row's open menu follows its own message: when the agent takes the one
/// it was opened on, the menu goes with it rather than turning into the
/// menu of the message that moves up.
#[test]
fn a_queued_messages_menu_closes_when_the_message_goes() {
    use iced::mouse;
    use iced::runtime::user_interface::{Cache, UserInterface};

    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.busy = true;
    snapshot.capabilities.queue_remove = true;
    snapshot.queued_messages = ["First", "Second", "Third"]
        .map(|text| {
            let mut message = chat::QueuedMessage::new(text.into(), text.into());
            message.delivery = chat::QueueDelivery::NextTurn;
            message
        })
        .into();
    let row = iced::Point::new(200.0, step::GAP_XS + design::ROW_HEIGHT * 1.5);
    // What pressing every place the menu could put an entry does.
    let pressed = |runtime: &mut Runtime, first_goes: bool| -> Vec<String> {
        let all = runtime.snapshot.queued_messages.clone();
        let mut removed = Vec::new();
        for down in (0..200).step_by(12) {
            Arc::make_mut(&mut runtime.snapshot).queued_messages = all.clone();
            let mut renderer = crate::app::tests::headless_renderer();
            let mut cache = Cache::new();
            let mut messages: Vec<Message> = Vec::new();
            let mut frame = |runtime: &Runtime, events: &[iced::Event], at: iced::Point| {
                let mut ui = UserInterface::build(
                    runtime.queue_view(false, true, 900.0).unwrap(),
                    iced::Size::new(900.0, 600.0),
                    std::mem::take(&mut cache),
                    &mut renderer,
                );
                let _ = ui.update(
                    events,
                    mouse::Cursor::Available(at),
                    &mut renderer,
                    &mut iced::advanced::clipboard::Null,
                    &mut messages,
                );
                cache = ui.into_cache();
            };
            let button = |button, down: bool| {
                iced::Event::Mouse(if down {
                    mouse::Event::ButtonPressed(button)
                } else {
                    mouse::Event::ButtonReleased(button)
                })
            };
            frame(runtime, &[], row);
            frame(
                runtime,
                &[
                    button(mouse::Button::Right, true),
                    button(mouse::Button::Right, false),
                ],
                row,
            );
            frame(
                runtime,
                &[iced::Event::Window(iced::window::Event::RedrawRequested(
                    std::time::Instant::now(),
                ))],
                row,
            );
            if first_goes {
                Arc::make_mut(&mut runtime.snapshot)
                    .queued_messages
                    .remove(0);
            }
            let entry = row + iced::Vector::new(60.0, down as f32);
            frame(runtime, &[], entry);
            frame(runtime, &[button(mouse::Button::Left, true)], entry);
            frame(runtime, &[button(mouse::Button::Left, false)], entry);
            removed.extend(messages.into_iter().filter_map(|message| match message {
                Message::ChatUi(Action::RemoveQueued(_, QueueEntry::Provider(id))) => Some(id),
                _ => None,
            }));
        }
        Arc::make_mut(&mut runtime.snapshot).queued_messages = all;
        removed
    };
    let removed = pressed(&mut runtime, false);
    assert!(
        !removed.is_empty() && removed.iter().all(|id| id == "First"),
        "the menu removes the message it was opened on: {removed:?}"
    );
    assert_eq!(pressed(&mut runtime, true), Vec::<String>::new());
}

/// A message already with the agent renders under the unified `"Next step"`
/// timing label (no `"Sent"` split) while keeping its non-removable tooltip
/// alongside `NextTurn` rows.
#[test]
fn with_agent_message_renders_under_next_step_without_sent_split() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.busy = true;
    snapshot.queued_messages = [
        chat::QueueDelivery::WithAgent,
        chat::QueueDelivery::NextTurn,
        chat::QueueDelivery::NextTurn,
    ]
    .into_iter()
    .enumerate()
    .map(|(index, delivery)| {
        let mut message = chat::QueuedMessage::new(index.to_string(), format!("Message {index}"));
        message.delivery = delivery;
        message
    })
    .collect();
    let (_, names) = queue_shown(&runtime, 900.0);
    for expected in ["Next step. With the agent", "Next turn. "] {
        assert!(
            names.iter().any(|name| name.starts_with(expected)),
            "{expected} in {names:?}"
        );
    }
    assert!(
        !names.iter().any(|name| name.starts_with("Sent.")),
        "no Sent split: {names:?}"
    );
    // Folded, it shows the first message in order.
    runtime.queue_collapsed = true;
    let size = iced::Size::new(900.0, 400.0);
    let shown = texts(&mut runtime.queue_view(false, true, 900.0).unwrap(), size);
    assert!(shown.iter().any(|text| text == "Message 0"), "{shown:?}");
}

/// Follow-ups held for an update say so on their rows too, never that they
/// go with the turn.
#[test]
fn messages_held_for_an_update_do_not_promise_the_next_turn() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    runtime.update_holds = true;
    for count in 1..=2 {
        runtime.followups.push(super::super::Followup::new(
            count,
            format!("Message {count}"),
            Vec::new(),
            None,
        ));
        let (_, names) = queue_shown(&runtime, 900.0);
        assert!(
            names
                .iter()
                .any(|name| name.contains("Sent once the update is installed")),
            "{names:?}"
        );
        assert!(!names.iter().any(|name| name.contains("turn")), "{names:?}");
    }
    // What the provider holds goes with its turn, whatever the update does.
    runtime.followups.clear();
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.busy = true;
    snapshot.queued_messages = ["a", "b"]
        .map(|id| {
            let mut message = chat::QueuedMessage::new(id.into(), id.into());
            message.delivery = chat::QueueDelivery::NextTurn;
            message
        })
        .into();
    let (_, names) = queue_shown(&runtime, 900.0);
    assert!(
        names.iter().any(|name| name.starts_with("1. Next turn. ")),
        "{names:?}"
    );
}

/// Folded, a message of files alone is named by them.
#[test]
fn a_folded_queue_names_a_message_of_files_alone() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    runtime.queue_collapsed = true;
    for (id, text, path) in [(0, "", "/work/notes.txt"), (1, "Later", "/work/b.txt")] {
        runtime.followups.push(super::super::Followup::new(
            id,
            text.into(),
            vec![Attachment::file(path)],
            None,
        ));
    }
    let size = iced::Size::new(900.0, 400.0);
    let shown = texts(&mut runtime.queue_view(false, true, 900.0).unwrap(), size);
    assert!(shown.iter().any(|text| text == "notes.txt"), "{shown:?}");
}

/// A long message's hover says where it stops short, and a message that fits
/// is said whole.
#[test]
fn a_queued_messages_hover_marks_what_it_leaves_out() {
    assert_eq!(super::queue_hover(" Check the build\n"), "Check the build");
    let long = "λ".repeat(4096);
    let shown = super::queue_hover(&long);
    assert!(shown.ends_with('…') && shown.len() <= super::QUEUE_HOVER_BYTES + '…'.len_utf8());
    let tall = "- item\n".repeat(80);
    let shown = super::queue_hover(&tall);
    assert!(shown.ends_with('…') && shown.lines().count() == super::QUEUE_HOVER_LINES);
}

#[test]
fn send_now_is_offered_only_while_the_running_turn_can_take_the_queue() {
    let mut runtime = Runtime::draft(
        Target {
            card: CardId::new(),
            generation: 0,
        },
        chat::Session {
            id: crate::model::TerminalId::new(),
            launch: chat::Launch {
                provider: Provider::Claude,
                recipe: crate::model::LaunchRecipe::shell(PathBuf::from("/unused")).unwrap(),
                session_id: None,
                draft_model: None,
            },
            proof: None,
            terminal: None,
            owned_codex_listener: None,
            native_continuity: chat::NativeContinuity::ReconnectOnly,
        },
        Snapshot::default(),
        true,
        crate::settings::SyntaxTheme::default(),
    );
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.capabilities.queue_remove = true;
    snapshot.queued_messages = vec![
        chat::QueuedMessage::new("a".into(), "First".into()),
        chat::QueuedMessage::new("b".into(), "Second".into()),
    ];
    snapshot.busy = true;
    // Without the provider's say-so the queue waits for the turn.
    assert_eq!(runtime.send_now_count(), 0);
    assert!(!runtime.can_send_now());
    assert_eq!(runtime.queue_title(2), "Queued · 2");

    Arc::make_mut(&mut runtime.snapshot)
        .capabilities
        .send_queued_now = true;
    assert_eq!(runtime.send_now_count(), 2);
    assert!(runtime.can_send_now());
    assert_eq!(runtime.queue_title(2), "Queued · 2");

    // A message on its way back to the composer does not go early.
    runtime.taken_back.push("b".into());
    assert_eq!(runtime.send_now_count(), 1);
    runtime.taken_back.clear();

    // One request at a time, and the heading says when the messages go:
    // on their way until Claude answers, then at the turn's next step,
    // which a compaction can hold up for minutes, so it never claims they
    // are being sent now.
    for (state, title) in [
        (chat::SendNow::Requested, "Queued · 2 · sending now…"),
        (
            chat::SendNow::Delivering,
            "Queued · 2 · goes in at Claude Code's next step",
        ),
    ] {
        Arc::make_mut(&mut runtime.snapshot).send_now = Some(state);
        assert!(!runtime.can_send_now());
        assert_eq!(runtime.queue_title(2), title);
    }
    Arc::make_mut(&mut runtime.snapshot).send_now = Some(chat::SendNow::Stopped);
    assert!(!runtime.can_send_now());
    assert_eq!(
        runtime.queue_title(2),
        "Queued · 2 · reply cut short, sending now…"
    );
    // Declined leaves the queue to the turn, not to be asked again until
    // the queue changes.
    Arc::make_mut(&mut runtime.snapshot).send_now = Some(chat::SendNow::Declined);
    assert!(!runtime.can_send_now());
    assert_eq!(runtime.queue_title(2), "Queued · 2 · couldn't send early");

    // Between turns the queue starts on its own; nothing to send early.
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.send_now = None;
    snapshot.busy = false;
    assert_eq!(runtime.send_now_count(), 0);
    assert!(!runtime.can_send_now());
    assert!(!runtime.queue_held());
    assert_eq!(runtime.queue_title(2), "Queued · 2");
    // Unless the provider holds it, as an ACP agent does after a stop or a
    // refusal: then nothing would send it but the reader, and the heading
    // says so beside Send now.
    Arc::make_mut(&mut runtime.snapshot)
        .capabilities
        .queue_holds = true;
    assert!(runtime.queue_held());
    assert_eq!(runtime.send_now_count(), 2);
    assert!(runtime.can_send_now());
    assert_eq!(runtime.queue_title(2), "Queued · 2 · waiting for you");
    assert!(runtime.queue_view(false, true, 900.0).is_some());
    // Without a turn running Send now needs no say-so to steer.
    Arc::make_mut(&mut runtime.snapshot)
        .capabilities
        .send_queued_now = false;
    assert!(runtime.can_send_now());
    // A turn running sends the queue when it ends, so it is not held.
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.capabilities.send_queued_now = true;
    snapshot.busy = true;
    assert!(!runtime.queue_held());
    assert_eq!(runtime.queue_title(2), "Queued · 2");
    runtime.disconnected = true;
    assert!(!runtime.can_send_now());
    runtime.disconnected = false;
    // While the turn is being stopped it takes nothing: the queue says why
    // in place of Send now, and what is written waits for the stop.
    Arc::make_mut(&mut runtime.snapshot).capabilities.steer = true;
    assert_eq!(runtime.submit_modes()[0], PromptMode::Steer);
    Arc::make_mut(&mut runtime.snapshot).detail = chat::TURN_STOPPING.into();
    assert!(!runtime.can_send_now());
    assert!(runtime.send_now_control(false, true, 2, 900.0).is_none());
    assert_eq!(
        runtime.send_now_waits().as_deref(),
        Some(
            "Claude Code is stopping this turn. They go with your next message, even one you \
             write now, or with Send now once it has stopped."
        )
    );
    assert_eq!(
        runtime.queue_title(1),
        "Queued · 1 · waits for you after the stop"
    );
    assert_eq!(runtime.submit_modes(), [PromptMode::Queue]);
    assert_eq!(
        runtime.conversation_status_base(false).1,
        chat::TURN_STOPPING
    );
    Arc::make_mut(&mut runtime.snapshot).detail = "Working".into();
    assert!(runtime.can_send_now());

    // The control fits beside the heading at narrow and wide widths.
    let renderer = crate::app::tests::headless_renderer();
    for width in [320.0, 960.0] {
        let mut element = runtime.queue_view(false, true, width).unwrap();
        let mut tree = iced::advanced::widget::Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &iced::advanced::layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, 1000.0)),
        );
        assert_eq!(node.size().width, width);
    }
}

#[test]
fn overscan_skips_warm_parent_and_child_transcript_descriptors_until_reveal() {
    let items = frame_cost::transcript(64);
    let (runtime, handle) = frame_cost::live_runtime(&items);
    let target = runtime.target;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    let child = native_child_fixture();
    let child_id = child.id.clone();
    snapshot.subagents = vec![chat::Subagent {
        items: items
            .into_iter()
            .map(|mut item| {
                item.id = format!("child-{}", item.id);
                Arc::new(item)
            })
            .collect(),
        ..child
    }];
    handle.publish_snapshot_for_test(snapshot);
    app.chat_runtime_mut(target).unwrap().refresh();

    let describe = |runtime: &Runtime| {
        let before = TRANSCRIPT_ROWS.with(std::cell::Cell::get);
        drop(view_at(runtime, 720.0));
        TRANSCRIPT_ROWS.with(std::cell::Cell::get) - before
    };
    for selected in [None, Some(child_id)] {
        drop(app.handle_chat_ui(Action::SelectSubagent(target, selected.clone())));
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert_eq!(runtime.selected_subagent, selected);
        preparation::drain_fixture(runtime);
        let visible = describe(runtime);
        assert!(visible >= 64, "the shown transcript has prepared rows");

        runtime.set_visible(false).unwrap();
        assert!(
            runtime.warm.is_some(),
            "the pane still owns the prepared rows"
        );
        assert_eq!(describe(runtime), 0, "overscan skips the hidden body");

        runtime.set_visible(true).unwrap();
        preparation::drain_fixture(runtime);
        assert_eq!(describe(runtime), visible, "reveal restores all rows");
    }
}

/// A transcript row is kept for as long as its fingerprint holds, and it is
/// built with the accent its links are drawn in. An accent change keeps the
/// theme's darkness, so it has to change the fingerprint itself (#3583).
#[test]
fn a_new_accent_builds_the_transcript_rows_again() {
    use cosmic::cosmic_theme::palette::Srgba;
    let (runtime, _handle) = frame_cost::live_runtime(&frame_cost::transcript(2));
    let system = |accent: Srgba| {
        let mut theme = cosmic::Theme::dark().cosmic().clone();
        theme.accent.base = accent;
        theme.accent_text = Some(accent);
        cosmic::Theme::system(Arc::new(theme))
    };
    let revisions = |theme: &cosmic::Theme| {
        let mut rows = VirtualRows::new();
        runtime.push_turn_rows(
            &mut rows,
            &runtime.turns[0],
            super::super::layout::READING_COLUMN,
            design::markdown_settings(theme, design::TEXT_TRANSCRIPT),
            true,
        );
        rows.children
            .iter()
            // The gaps between rows draw nothing to tint.
            .filter(|row| row.revision != u64::from(row.estimate.to_bits()))
            .map(|row| row.revision)
            .collect::<Vec<_>>()
    };
    let blue = system(Srgba::new(0.2, 0.4, 0.9, 1.0));
    let orange = system(Srgba::new(0.9, 0.5, 0.1, 1.0));
    let kept = revisions(&blue);
    assert!(!kept.is_empty());
    assert_eq!(
        kept,
        revisions(&blue.clone()),
        "the same theme keeps every row"
    );
    let accented = revisions(&orange);
    assert_eq!(kept.len(), accented.len());
    for (before, after) in kept.iter().zip(&accented) {
        assert_ne!(before, after, "every row is built again in the new accent");
    }
}

/// The model picker's controls once laid out: each mounted control's id and
/// bounds, and the accessible name and description of everything named.
struct PickerLayout {
    controls: Vec<(widget::Id, iced::Rectangle)>,
    names: Vec<(String, Option<String>)>,
}

impl PickerLayout {
    fn of(element: &mut Element<'_, Message>) -> Self {
        Self::with_messages(element, None).0
    }

    /// Lays `element` out and, given an id, clicks that control and returns
    /// what the click published.
    fn with_messages(
        element: &mut Element<'_, Message>,
        clicked: Option<&widget::Id>,
    ) -> (Self, Vec<Message>) {
        use iced::advanced::{
            Layout, layout,
            widget::{Operation, Tree, operation::Focusable},
        };
        #[derive(Default)]
        struct Controls(Vec<(widget::Id, iced::Rectangle)>);
        impl Operation for Controls {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn focusable(
                &mut self,
                id: Option<&widget::Id>,
                bounds: iced::Rectangle,
                _state: &mut dyn Focusable,
            ) {
                if let Some(id) = id {
                    self.0.push((id.clone(), bounds));
                }
            }
        }
        let renderer = crate::app::tests::headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let viewport = iced::Rectangle::new(iced::Point::ORIGIN, iced::Size::new(900.0, 900.0));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, viewport.size()),
        );
        let controls = operated(element, &mut tree, &node, &renderer, Controls::default());
        let accessible = element.as_widget().a11y_nodes(
            Layout::new(&node),
            &tree,
            iced::mouse::Cursor::Unavailable,
        );
        fn walk(tree: &iced_accessibility::A11yTree, names: &mut Vec<(String, Option<String>)>) {
            for node in a11y_nodes(tree) {
                if let Some(name) = node.node().label() {
                    names.push((
                        name.to_owned(),
                        node.node().description().map(str::to_owned),
                    ));
                }
            }
        }
        let mut names = Vec::new();
        walk(&accessible, &mut names);
        let mut messages = Vec::new();
        if let Some(id) = clicked {
            let point = controls
                .0
                .iter()
                .find(|(found, _)| found == id)
                .unwrap_or_else(|| panic!("{id:?} is mounted"))
                .1
                .center();
            click(
                element,
                &mut tree,
                Layout::new(&node),
                &renderer,
                iced::mouse::Cursor::Available(point),
                &viewport,
                &mut messages,
            );
        }
        (
            Self {
                controls: controls.0,
                names,
            },
            messages,
        )
    }

    fn mounts(&self, id: &widget::Id) -> bool {
        self.controls.iter().any(|(found, _)| found == id)
    }

    /// What the control named `name` says of itself. A text drawing the
    /// same words is named too, and describes nothing.
    fn description(&self, name: &str) -> Option<&str> {
        let mut named = self
            .names
            .iter()
            .filter(|(found, _)| found == name)
            .peekable();
        assert!(
            named.peek().is_some(),
            "{name} is named among {:?}",
            self.names
        );
        named.find_map(|(_, description)| description.as_deref())
    }
}

fn picker_offers<'a>(codex: &'a [chat::Model], claude: &'a [chat::Model]) -> [Offer<'a>; 2] {
    [
        Offer {
            provider: Provider::Codex,
            models: codex,
            catalog: None,
        },
        Offer {
            provider: Provider::Claude,
            models: claude,
            catalog: None,
        },
    ]
}

/// A draft's rail shows one provider's models at a time, and browsing
/// another lists its models without choosing any of them.
#[test]
fn the_model_rail_lists_only_the_provider_it_shows() {
    let codex = [model("gpt-5.5", "GPT-5.5")];
    let claude = [model("opus", "Opus 5.5"), model("sonnet", "Sonnet 5.5")];
    let offers = picker_offers(&codex, &claude);
    let target = Target {
        card: CardId::new(),
        generation: 1,
    };
    let choice = |provider: Provider, id: &str| {
        card_control_id(
            target.card,
            &format!("chat-model-choice-{provider:?}-named-{id}"),
        )
    };
    for (browsing, shown, hidden) in [
        (
            Provider::Claude,
            choice(Provider::Claude, "opus"),
            choice(Provider::Codex, "gpt-5.5"),
        ),
        (
            Provider::Codex,
            choice(Provider::Codex, "gpt-5.5"),
            choice(Provider::Claude, "opus"),
        ),
    ] {
        let (mut list, matches) = model_list(
            target,
            &offers,
            true,
            (Provider::Claude, Some("opus")),
            "",
            browsing,
        );
        assert_eq!(matches, [browsing]);
        let laid = PickerLayout::of(&mut list);
        assert!(laid.mounts(&shown), "{browsing:?} lists its own models");
        assert!(
            !laid.mounts(&hidden),
            "{browsing:?} lists no other provider's"
        );
        // The conversation's own model keeps its check where it is listed.
        if browsing == Provider::Claude {
            assert_eq!(laid.description("Opus 5.5"), Some("Selected"));
        }

        let mut rail = model_rail(target, &offers, browsing, None);
        let rail = PickerLayout::of(&mut rail);
        assert_eq!(
            rail.description(family_label(browsing)),
            Some("Showing its models")
        );
        for offer in &offers {
            assert!(rail.mounts(&card_control_id(
                target.card,
                &format!("chat-model-rail-{:?}", offer.provider),
            )));
            if offer.provider != browsing {
                assert_eq!(rail.description(family_label(offer.provider)), None);
            }
        }
    }
}

/// Picking a provider on the rail browses it, giving way to its list even
/// from a search; reopening the picker starts on the conversation's own.
#[test]
fn picking_a_rail_provider_is_transient_picker_state() {
    let (mut app, target, _handle) = mounted_chat(&frame_cost::transcript(1));
    let picker = |app: &Cagents| {
        let Some(CardRuntime::Chat(runtime)) = app.cards.get(&target.card) else {
            panic!("chat");
        };
        runtime
            .model_picker
            .as_ref()
            .map(|picker| (picker.query.clone(), picker.provider))
    };
    drop(app.update(action(Action::ModelPicker(target, true))));
    assert_eq!(picker(&app), Some((String::new(), None)));
    drop(app.update(action(Action::ModelQuery(target, "gpt".into()))));
    drop(app.update(action(Action::ModelRail(target, Provider::Codex))));
    assert_eq!(picker(&app), Some((String::new(), Some(Provider::Codex))));
    drop(app.update(action(Action::ModelPicker(target, false))));
    assert_eq!(picker(&app), None);
    // A closed picker has no rail to pick from.
    drop(app.update(action(Action::ModelRail(target, Provider::Codex))));
    assert_eq!(picker(&app), None);
    drop(app.update(action(Action::ModelPicker(target, true))));
    assert_eq!(picker(&app), Some((String::new(), None)));
}

/// A search spans every provider whatever the rail showed: providers with
/// matches carry a dot, the rest recede, and Enter takes the top match.
#[test]
fn a_model_search_spans_providers_and_marks_those_with_matches() {
    let codex = [
        model("gpt-5.5", "GPT-5.5"),
        model("gpt-5.5-mini", "GPT-5.5 mini"),
    ];
    let claude = [model("opus", "Opus 5.5")];
    let offers = picker_offers(&codex, &claude);
    let target = Target {
        card: CardId::new(),
        generation: 1,
    };
    let (mut list, matches) = model_list(
        target,
        &offers,
        true,
        (Provider::Claude, Some("opus")),
        "gpt",
        Provider::Claude,
    );
    assert_eq!(matches, [Provider::Codex]);
    let field = card_control_id(target.card, "chat-model-search");
    let laid = PickerLayout::of(&mut list);
    assert!(laid.mounts(&card_control_id(
        target.card,
        "chat-model-choice-Codex-named-gpt-5.5-mini"
    )));
    assert!(!laid.mounts(&card_control_id(
        target.card,
        "chat-model-choice-Claude-named-opus"
    )));
    assert!(laid.mounts(&field));

    let mut rail = model_rail(target, &offers, Provider::Claude, Some(&matches));
    let rail = PickerLayout::of(&mut rail);
    assert_eq!(rail.description("Codex"), Some("Has matching models"));
    assert_eq!(rail.description("Claude"), Some("No matching models"));

    // Enter in the field takes the first match, under Codex.
    let rows = model_rows(&offers, "gpt", true);
    assert_eq!(rows[0].0, Provider::Codex);
    assert!(matches!(
        rows[0].1[0].choose(target, true),
        Message::ChatUi(Action::DraftModel(_, Provider::Codex, Some(ref id))) if id == "gpt-5.5"
    ));
}

/// The keyboard stays in the model search while it narrows the list, so
/// the search names the model Enter takes to a screen reader: a combo box
/// over the models' list box whose active descendant is that row, while the
/// option marked selected is the model the conversation is on.
#[test]
fn the_model_search_names_the_model_enter_takes_to_assistive_technologies() {
    use iced_accessibility::{
        A11yId, IdEq,
        accesskit::{NodeId, Role},
    };
    let codex = [
        model("gpt-5.5", "GPT-5.5"),
        model("gpt-5.5-mini", "GPT-5.5 mini"),
    ];
    let claude = [model("opus", "Opus 5.5")];
    let offers = picker_offers(&codex, &claude);
    let target = Target {
        card: CardId::new(),
        generation: 1,
    };
    let renderer = crate::app::tests::headless_renderer();
    let row = |control: &str| NodeId::from(A11yId::from(card_option_id(target.card, control)));
    let read = |query: &str| {
        let (mut list, _) = model_list(
            target,
            &offers,
            true,
            (Provider::Codex, Some("gpt-5.5-mini")),
            query,
            Provider::Codex,
        );
        let (tree, node) = laid_out(&mut list, &renderer, iced::Size::new(500.0, 800.0));
        list.as_widget().a11y_nodes(
            iced::advanced::Layout::new(&node),
            &tree,
            iced::mouse::Cursor::Unavailable,
        )
    };
    let accessible = read("gpt");
    let nodes: Vec<_> = a11y_nodes(&accessible).collect();
    let by_id = |id: NodeId| {
        let id = A11yId::from(id);
        nodes
            .iter()
            .find(|node| IdEq::eq(node.id(), &id))
            .map(|node| node.node())
            .expect("the node is in the tree")
    };
    let field = nodes
        .iter()
        .map(|node| node.node())
        .find(|node| node.role() == Role::EditableComboBox)
        .expect("the search reads as a combo box");
    let top = row("chat-model-choice-Codex-named-gpt-5.5");
    let current = row("chat-model-choice-Codex-named-gpt-5.5-mini");
    assert_eq!(field.active_descendant(), Some(top));
    let [list] = field.controls() else {
        panic!("the search controls one list: {:?}", field.controls());
    };
    let list = by_id(*list);
    assert_eq!(list.role(), Role::ListBox);
    assert!(list.children().contains(&top) && list.children().contains(&current));
    assert_eq!(by_id(top).role(), Role::ListBoxOption);
    assert_eq!(by_id(top).is_selected(), Some(false));
    assert_eq!(by_id(current).is_selected(), Some(true));

    // A provider that lists a model twice gets a node for each row.
    let doubled = [model("gpt-5.5", "GPT-5.5"), model("gpt-5.5", "GPT-5.5")];
    let doubled_offers = picker_offers(&doubled, &claude);
    let (mut list, _) = model_list(
        target,
        &doubled_offers,
        true,
        (Provider::Claude, Some("opus")),
        "",
        Provider::Codex,
    );
    let (tree, node) = laid_out(&mut list, &renderer, iced::Size::new(500.0, 800.0));
    let accessible = list.as_widget().a11y_nodes(
        iced::advanced::Layout::new(&node),
        &tree,
        iced::mouse::Cursor::Unavailable,
    );
    let listbox = a11y_nodes(&accessible)
        .map(|node| node.node())
        .find(|node| node.role() == Role::ListBox)
        .expect("the models are a list box");
    let mut children = listbox.children().to_vec();
    let count = children.len();
    children.sort_unstable();
    children.dedup();
    assert_eq!(children.len(), count, "no node is listed twice");
    drop(list);

    // An empty search takes nothing on Enter, so names no model.
    let accessible = read("");
    let field = a11y_nodes(&accessible)
        .map(|node| node.node())
        .find(|node| node.role() == Role::EditableComboBox)
        .expect("the search reads as a combo box");
    assert_eq!(field.active_descendant(), None);
}

/// A provider that lists the same completion twice gets a node for each
/// row, since one node in two places is a tree assistive technology
/// refuses, and each keeps its node from one frame to the next.
#[test]
fn repeated_completions_are_distinct_options() {
    let row = completion::Candidate {
        kind: completion::Kind::Command,
        name: "review",
        also: &[],
        insertion: Cow::Borrowed("/review"),
        description: "",
    };
    let rows = [row.clone(), row];
    let card = CardId::new();
    let ids = completion_row_ids(card, &rows);
    assert_ne!(ids[0], ids[1]);
    assert_eq!(ids, completion_row_ids(card, &rows));
}

#[test]
fn a_draft_can_add_a_provider_even_before_it_has_a_second_one() {
    let (mut runtime, _handle) = furnished_runtime();
    runtime.connection = Connection::Draft;
    runtime.model_picker = Some(ModelPicker::default());
    let card = runtime.target.card;
    let add = card_control_id(card, "chat-add-provider");
    for count in [1, MODEL_FAMILIES.len()] {
        let offers = MODEL_FAMILIES
            .iter()
            .take(count)
            .map(|&provider| Offer {
                provider,
                models: &[],
                catalog: None,
            })
            .collect();
        let mut menu = runtime.model_search(offers, None).unwrap();
        let (layout, messages) = PickerLayout::with_messages(&mut menu, Some(&add));
        assert_eq!(
            layout.mounts(&card_control_id(card, "chat-model-rail-Codex")),
            count > 1
        );
        assert!(messages.iter().any(|message| matches!(
            message,
            Message::AccountUi(crate::app::account_ui::Action::OpenAddMenu)
        )));
    }
}

/// A started conversation can switch only among its own provider's models,
/// so it omits the redundant provider rail and lists only its own models.
#[test]
fn a_started_conversations_rail_holds_only_its_provider() {
    let codex = [model("gpt-5.5", "GPT-5.5")];
    let claude = [model("opus", "Opus 5.5")];
    let (mut runtime, _handle) = furnished_runtime();
    runtime.model_picker = Some(ModelPicker {
        query: String::new(),
        // Even a provider somehow left picked is not offered.
        provider: Some(Provider::Codex),
    });
    assert!(!runtime.is_draft());
    let card = runtime.target.card;
    let mut menu = runtime
        .model_search(picker_offers(&codex, &claude).into(), None)
        .expect("open model picker");
    let laid = PickerLayout::of(&mut menu);
    assert!(!laid.names.iter().any(|(name, _)| name == "Codex"));
    let tile = card_control_id(card, "chat-model-rail-Claude");
    assert!(
        !laid.mounts(&tile),
        "a single-provider picker omits the redundant provider rail"
    );
    assert!(laid.mounts(&card_control_id(
        card,
        "chat-model-choice-Claude-named-claude-sonnet-4-5"
    )));
}

#[test]
fn redundant_model_ids_are_suppressed_while_informative_ids_stay() {
    assert!(redundant_model_id("Opus 5.5", "opus"));
    assert!(redundant_model_id("Fable 5.2", "fable"));
    assert!(redundant_model_id("Sonnet 5.5", "sonnet"));
    assert!(redundant_model_id("Haiku 5.5", "haiku"));
    assert!(redundant_model_id("Fable 5.1", "claude-fable-5-1"));
    assert!(!redundant_model_id(
        "Haiku 4.5",
        "claude-haiku-4-5-20251001"
    ));
    assert_eq!(
        default_display_parts("Default (Opus 5.5)"),
        Some("Opus 5.5")
    );
    assert_eq!(default_display_parts("Default model"), None);
}

/// Reasoning effort is one segmented control: each level a segment named in
/// full, the chosen one selected, and pressing one chooses it.
#[test]
fn the_effort_control_selects_a_level() {
    let model = chat::Model {
        id: "model-a".into(),
        label: "Model A".into(),
        reasoning: ["low", "medium", "high", "xhigh", "max"]
            .map(str::to_owned)
            .into(),
    };
    let target = Target {
        card: CardId::new(),
        generation: 1,
    };
    let high = card_control_id(target.card, "chat-reasoning-choice-2");
    let mut control = reasoning_control(target, &model, Some("high"), Some(Some("low")), None);
    let (laid, messages) = PickerLayout::with_messages(&mut control, Some(&high));
    assert_eq!(laid.description("Low"), Some("Selected"));
    assert_eq!(laid.description("Default (High)"), None);
    assert_eq!(laid.description("Extra high"), None);
    assert!(
        messages.iter().any(|message| matches!(message,
            Message::ChatUi(Action::Reasoning(actual, id, Some(effort)))
                if *actual == target && id == "model-a" && effort == "high")),
        "{messages:?}"
    );
    // Every segment shares one row.
    let rows: Vec<_> = (0..5)
        .map(|index| card_control_id(target.card, &format!("chat-reasoning-choice-{index}")))
        .chain([card_control_id(
            target.card,
            "chat-reasoning-choice-default",
        )])
        .map(|id| {
            laid.controls
                .iter()
                .find(|(found, _)| *found == id)
                .unwrap()
                .1
                .y
        })
        .collect();
    assert!(rows.windows(2).all(|pair| pair[0] == pair[1]), "{rows:?}");
    assert_eq!(effort_segment_label("xhigh"), "XHigh");
    assert_eq!(effort_segment_label("medium"), "Med");
}

/// An ACP catalog with a dozen reasoning levels, or a long provider-defined
/// label, switches from narrow segments to full-width scrollable rows inside
/// the picker width so every level stays readable and selectable.
#[test]
fn large_or_long_reasoning_catalog_uses_full_width_rows() {
    let target = Target {
        card: CardId::new(),
        generation: 1,
    };

    // 12 levels + Default (13 choices), including a long provider-defined label.
    let levels: Vec<String> = (1..=11)
        .map(|index| format!("Budget {index}"))
        .chain([String::from("Extended deep analysis (32k budget)")])
        .collect();
    let dozen = chat::Model {
        id: "acp-model".into(),
        label: "ACP Model".into(),
        reasoning: levels,
    };
    let mut control: Element<'_, Message> = widget::container(reasoning_control(
        target,
        &dozen,
        Some("Budget 3"),
        Some(Some("Budget 2")),
        None,
    ))
    .width(design::MODEL_POPUP_WIDTH)
    .into();
    let target_id = card_control_id(target.card, "chat-reasoning-choice-1");
    let (laid, messages) = PickerLayout::with_messages(&mut control, Some(&target_id));
    assert_eq!(laid.description("Budget 2"), Some("Selected"));
    assert_eq!(laid.description("Default (Budget 3)"), None);
    assert!(
        laid.names
            .iter()
            .any(|(name, _)| name == "Extended deep analysis (32k budget)"),
        "{:?}",
        laid.names
    );
    assert!(
        messages.iter().any(|message| matches!(message,
            Message::ChatUi(Action::Reasoning(actual, id, Some(effort)))
                if *actual == target && id == "acp-model" && effort == "Budget 2")),
        "{messages:?}"
    );
    // Every choice gets a full-width row on its own vertical slot (never < 22 px).
    let choice_bounds: Vec<_> = std::iter::once(card_control_id(
        target.card,
        "chat-reasoning-choice-default",
    ))
    .chain(
        (0..12)
            .map(|index| card_control_id(target.card, &format!("chat-reasoning-choice-{index}"))),
    )
    .map(|id| {
        laid.controls
            .iter()
            .find(|(found, _)| *found == id)
            .unwrap_or_else(|| panic!("missing reasoning choice {id:?}"))
            .1
    })
    .collect();
    assert!(
        choice_bounds.iter().all(|bounds| bounds.width >= 200.0),
        "expected full-width rows, got {choice_bounds:?}"
    );
    assert!(
        choice_bounds.windows(2).all(|pair| pair[1].y > pair[0].y),
        "expected stacked rows, got {choice_bounds:?}"
    );

    // Even a small catalog switches to full-width rows when a label is too long
    // for a horizontal segment.
    let long_label = chat::Model {
        id: "acp-long".into(),
        label: "ACP Long".into(),
        reasoning: ["Fast", "Extended reasoning budget"]
            .map(str::to_owned)
            .into(),
    };
    let mut control: Element<'_, Message> = widget::container(reasoning_control(
        target,
        &long_label,
        None,
        Some(Some("Extended reasoning budget")),
        None,
    ))
    .width(design::MODEL_POPUP_WIDTH)
    .into();
    let long_id = card_control_id(target.card, "chat-reasoning-choice-1");
    let (laid, messages) = PickerLayout::with_messages(&mut control, Some(&long_id));
    assert_eq!(
        laid.description("Extended reasoning budget"),
        Some("Selected")
    );
    assert!(
        messages.iter().any(|message| matches!(message,
            Message::ChatUi(Action::Reasoning(actual, id, Some(effort)))
                if *actual == target && id == "acp-long" && effort == "Extended reasoning budget")),
        "{messages:?}"
    );
    let default_bounds = laid
        .controls
        .iter()
        .find(|(found, _)| *found == card_control_id(target.card, "chat-reasoning-choice-default"))
        .unwrap()
        .1;
    let long_bounds = laid
        .controls
        .iter()
        .find(|(found, _)| *found == long_id)
        .unwrap()
        .1;
    assert!(long_bounds.width >= 200.0, "{long_bounds:?}");
    assert!(
        long_bounds.y > default_bounds.y,
        "{default_bounds:?} vs {long_bounds:?}"
    );
}

/// Codex says what each of its levels is for, which a name such as "Ultra"
/// does not.
#[test]
fn a_described_effort_level_says_what_it_is_for() {
    let target = Target {
        card: CardId::new(),
        generation: 1,
    };
    let model = chat::Model {
        id: "gpt-6.3-astra".into(),
        label: "GPT-6.3-Astra".into(),
        reasoning: [
            "low",
            "medium",
            "high",
            "xhigh",
            "max",
            "ultra",
            "persistent",
        ]
        .map(str::to_owned)
        .into(),
    };
    let catalog = crate::account::cache::Catalog {
        models: vec![model.clone()],
        observed_at: 1,
        default_model: None,
        reasoning_defaults: Default::default(),
        effort_descriptions: [(
            model.id.clone(),
            [
                ("low", "Fast responses with lighter reasoning"),
                ("high", "Greater reasoning depth for complex problems"),
                ("ultra", "Maximum reasoning with automatic task delegation"),
            ]
            .map(|(level, words)| (level.to_owned(), words.to_owned()))
            .into(),
        )]
        .into(),
    };
    let mut control: Element<'_, Message> = widget::container(reasoning_control(
        target,
        &model,
        Some("medium"),
        Some(Some("low")),
        Some(&catalog),
    ))
    .width(design::MODEL_POPUP_WIDTH)
    .into();
    let laid = PickerLayout::of(&mut control);
    assert_eq!(
        laid.description("Ultra"),
        Some("Maximum reasoning with automatic task delegation")
    );
    assert_eq!(
        laid.description("Low"),
        Some("Selected. Fast responses with lighter reasoning")
    );
    assert_eq!(laid.description("Persistent"), None);
    // A name such as "High" says enough in the list.
    let texts = {
        let renderer = crate::app::tests::headless_renderer();
        let (mut tree, node) = laid_out(&mut control, &renderer, iced::Size::new(900.0, 900.0));
        operated(&mut control, &mut tree, &node, &renderer, Texts(Vec::new())).0
    };
    let shown = |words: &str| texts.iter().any(|text| text.contains(words));
    assert!(shown("automatic task delegation"), "{texts:?}");
    assert!(!shown("complex problems"), "{texts:?}");
}

/// The rail keeps the providers' own order whichever one the conversation
/// is on, so an icon stays where the reader last found it.
#[test]
fn the_model_rail_keeps_provider_order() {
    let codex = [model("gpt-5.5", "GPT-5.5")];
    let claude = [model("opus", "Opus 5.5")];
    let [codex_offer, claude_offer] = picker_offers(&codex, &claude);
    let target = Target {
        card: CardId::new(),
        generation: 1,
    };
    // A Claude draft lists its own provider first.
    let offers = [claude_offer, codex_offer];
    let mut rail = model_rail(target, &offers, Provider::Claude, None);
    let laid = PickerLayout::of(&mut rail);
    let order: Vec<_> = laid.controls.iter().map(|(id, _)| id.clone()).collect();
    assert_eq!(
        order,
        [
            card_control_id(target.card, "chat-model-rail-Codex"),
            card_control_id(target.card, "chat-model-rail-Claude"),
        ]
    );
}

/// The effort and fast mode belong to the conversation's model, so they
/// are not offered under another provider's models.
#[test]
fn browsing_another_provider_hides_the_conversations_settings() {
    let (mut runtime, _handle) = furnished_runtime();
    runtime.connection = Connection::Draft;
    let provider = runtime.session.launch.provider;
    let other = if provider == Provider::Codex {
        Provider::Claude
    } else {
        Provider::Codex
    };
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.ready = true;
    snapshot.capabilities.fast_mode = true;
    snapshot.fast_mode = Some(chat::FastMode {
        state: chat::FastModeState::Off,
        disabled_reason: None,
    });
    let own = snapshot.models.clone();
    let theirs = [model("gpt-5.5", "GPT-5.5")];
    let card = runtime.target.card;
    let effort = card_control_id(card, "chat-reasoning-choice-default");
    let fast = card_control_id(card, "chat-fast-mode");
    for (browsing, query, shown) in [
        (None, "", true),
        (Some(provider), "", true),
        (Some(other), "", false),
        // A search spans every provider, the conversation's included.
        (Some(other), "gpt", true),
    ] {
        runtime.model_picker = Some(ModelPicker {
            query: query.into(),
            provider: browsing,
        });
        let offers = vec![
            Offer {
                provider,
                models: &own,
                catalog: None,
            },
            Offer {
                provider: other,
                models: &theirs,
                catalog: None,
            },
        ];
        let mut menu = runtime.model_search(offers, None).unwrap();
        let laid = PickerLayout::of(&mut menu);
        assert_eq!(laid.mounts(&effort), shown, "{browsing:?} {query:?}");
        assert_eq!(laid.mounts(&fast), shown, "{browsing:?} {query:?}");
    }
}

/// The pane as it lays out at 600 by 800: each control's bounds by its
/// native accessible name, and the text it shows, in order.
fn strip_scene(runtime: &Runtime) -> (Vec<(String, iced::Rectangle)>, Vec<String>) {
    use iced::advanced::Layout;
    let mut element = view_at(runtime, 600.0);
    let renderer = crate::app::tests::headless_renderer();
    let (mut tree, node) = laid_out(&mut element, &renderer, iced::Size::new(600.0, 800.0));
    let accessible =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, iced::mouse::Cursor::Unavailable);
    let controls = a11y_nodes(&accessible)
        .filter_map(|node| {
            let label = node.node().label()?.to_owned();
            let bounds = node.node().bounds()?;
            Some((
                label,
                iced::Rectangle::new(
                    iced::Point::new(bounds.x0 as f32, bounds.y0 as f32),
                    iced::Size::new(bounds.width() as f32, bounds.height() as f32),
                ),
            ))
        })
        .collect();
    let texts = operated(&mut element, &mut tree, &node, &renderer, Texts(Vec::new()));
    (controls, texts.0)
}

fn control(controls: &[(String, iced::Rectangle)], name: &str) -> Option<iced::Rectangle> {
    controls
        .iter()
        .find(|(label, _)| label.starts_with(name))
        .map(|(_, bounds)| *bounds)
}

#[test]
fn the_new_activity_jump_floats_over_the_transcript_without_taking_a_row() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&frame_cost::transcript(12));
    Arc::make_mut(&mut runtime.snapshot)
        .subagents
        .push(native_child_fixture());
    // Well above the end of a long transcript.
    runtime.scroll = Scroll::new(0.0, 5_000.0, 400.0);
    let (quiet, _) = strip_scene(&runtime);
    assert_eq!(control(&quiet, "New activity"), None);
    runtime.unseen_activity = true;
    let (shown, texts) = strip_scene(&runtime);
    assert!(
        texts.iter().any(|text| text == "↓ New activity"),
        "{texts:?}"
    );
    let jump = control(&shown, "New activity").expect("the jump shows");
    let main = control(&shown, "Message").expect("the composer");
    // Nothing below the transcript moved for it.
    assert_eq!(control(&quiet, "Message"), Some(main));
    // It floats over the transcript's foot, centred, above the composer.
    assert!(jump.y + jump.height <= main.y, "{jump:?} over {main:?}");
    assert!(main.y - (jump.y + jump.height) < 2.0 * LATEST_JUMP_BAND);
    let centre = jump.x + jump.width / 2.0;
    assert!((centre - 300.0).abs() < 1.0, "{jump:?}");
    let (pressed, _) = key_control(
        runtime.latest_jump(false).unwrap(),
        card_control_id(runtime.target.card, LATEST_JUMP),
        key_press(keyboard::key::Named::Enter),
    );
    assert!(
        matches!(
            pressed.as_slice(),
            [Message::ChatUi(Action::JumpToLatest(target))] if *target == runtime.target
        ),
        "{pressed:?}"
    );
    // Disconnected, it stays, unable to act.
    runtime.disconnected = true;
    let (disconnected, _) = strip_scene(&runtime);
    assert!(control(&disconnected, "New activity").is_some());
}

#[test]
fn the_jump_never_covers_the_end_it_points_to() {
    let window = 400.0;
    let content = 2_000.0;
    let end = content - window;
    // At the end, and within the band the jump covers, the end is in view.
    for below in [0.0, PAGE_REACH, LATEST_JUMP_BAND] {
        assert!(
            !Scroll::new(end - below, content, window).leaves_room_for_jump(),
            "{below}px from the end"
        );
    }
    assert!(Scroll::new(end - LATEST_JUMP_BAND - 1.0, content, window).leaves_room_for_jump());
    // A transcript that fits has nowhere to jump to.
    assert!(!Scroll::new(0.0, 300.0, window).leaves_room_for_jump());
}

/// #3592, #5712: the bar over the composer is all that says whose
/// transcript is shown. It names the agent and says how it stands, then
/// offers its Stop and the way back, in that order, level with one another.
/// Nothing in the transcript repeats its state, and nothing waits above a
/// spinning "Working".
#[test]
fn a_selected_subagent_is_named_by_its_bar_alone() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    Arc::make_mut(&mut runtime.snapshot)
        .capabilities
        .stop_subagent = true;
    let mut child = native_child_fixture();
    child.model = Some("child-model".into());
    runtime.selected_subagent = Some(child.id.clone());
    Arc::make_mut(&mut runtime.snapshot).subagents.push(child);
    let (controls, texts) = strip_scene(&runtime);
    assert_eq!(
        texts.iter().filter(|text| text.contains("Working")).count(),
        1,
        "{texts:?}"
    );
    assert!(
        !texts
            .iter()
            .any(|text| text.contains("Waiting for subagent activity")),
        "{texts:?}"
    );
    // The task and the model are the bar's tooltip, not a row of their
    // own, and no row says the subagent is Claude's in a Claude chat.
    assert!(
        !texts.iter().any(|text| text.contains("Inspect repository")
            || text.contains("child-model")
            || text.contains("Claude")),
        "{texts:?}"
    );
    let identity = control(
        &controls,
        "Scout · Working · Model: child-model · Task: Inspect repository",
    )
    .unwrap_or_else(|| panic!("the bar says the rest: {controls:?}"));
    assert!(texts.iter().any(|text| text == "Scout"), "{texts:?}");
    assert!(texts.iter().any(|text| text == "Subagent"), "{texts:?}");
    // The way back leads the bar; Stop is the subagent's own, named for
    // what it stops, after its name. All three are level.
    let stop =
        control(&controls, "Stop Scout").unwrap_or_else(|| panic!("the bar's Stop: {controls:?}"));
    let back = control(&controls, "Back to the chat")
        .unwrap_or_else(|| panic!("the way back: {controls:?}"));
    let middle = |bounds: iced::Rectangle| bounds.y + bounds.height / 2.0;
    for other in [stop, back] {
        assert!(
            (middle(other) - middle(identity)).abs() < 2.0,
            "{other:?} level with {identity:?}"
        );
    }
    assert!(
        back.x + back.width <= identity.x,
        "{back:?} before {identity:?}"
    );
    assert!(
        stop.x >= identity.x + identity.width,
        "{stop:?} after {identity:?}"
    );
    // Its Stop says so in words, apart from the composer's, which stops
    // the whole turn.
    assert!(texts.iter().any(|text| text == "Stop"), "{texts:?}");
    // The bar sits on the composer, just above where the message is written.
    let composer = control(&controls, "Message").expect("the composer");
    assert!(composer.y > identity.y + identity.height, "{composer:?}");
    assert!(
        composer.y - (identity.y + identity.height) < 3.0 * design::DENSE_ROW_HEIGHT,
        "{identity:?} on {composer:?}"
    );

    // Settled, the bar says how the subagent ended, once, in words rather
    // than only by its mark, and there is nothing left to stop.
    for status in [chat::ToolStatus::Succeeded, chat::ToolStatus::Stopped] {
        Arc::make_mut(&mut runtime.snapshot).subagents[0].status = status;
        let child = runtime.snapshot.subagents[0].clone();
        let state = runtime.native_child_status(&child).to_owned();
        let (controls, texts) = strip_scene(&runtime);
        assert_eq!(
            texts.iter().filter(|text| **text == state).count(),
            1,
            "{status:?}: {texts:?}"
        );
        assert_eq!(control(&controls, "Stop Scout"), None, "{status:?}");
    }
    // With the times of its work, the stamp says how long it took.
    let mut step = said("scout-step", chat::Role::Assistant, "Looked around");
    step.started_at = Some(1_000);
    step.at = Some(1_000);
    let mut last = said("scout-last", chat::Role::Assistant, "Done");
    last.at = Some(193_000);
    let agent = &mut Arc::make_mut(&mut runtime.snapshot).subagents[0];
    agent.status = chat::ToolStatus::Succeeded;
    agent.items = vec![Arc::new(step), Arc::new(last)];
    let child = runtime.snapshot.subagents[0].clone();
    assert_eq!(runtime.child_outcome(&child), "Finished after 3m 12s");
    // Stopped, its last step is not when it ended, so no time is guessed
    // from it.
    Arc::make_mut(&mut runtime.snapshot).subagents[0].status = chat::ToolStatus::Stopped;
    let child = runtime.snapshot.subagents[0].clone();
    assert_eq!(
        runtime.child_outcome(&child),
        runtime.native_child_status(&child)
    );
}

/// A subagent waiting on the reader says on its bar what it waits for, in
/// the warning ink, once: the transcript's own closing "Waiting" would only
/// repeat it. Narrow, the bar gives its room to that and the name.
#[test]
fn a_waiting_subagents_bar_says_what_it_waits_for() {
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    let mut child = native_child_fixture();
    child.waiting = true;
    child.detail = "Waiting for your permission".into();
    runtime.selected_subagent = Some(child.id.clone());
    Arc::make_mut(&mut runtime.snapshot).subagents.push(child);
    let child = runtime.snapshot.subagents[0].clone();
    assert_eq!(
        runtime.subagent_state(&child),
        ("Waiting for your permission".to_owned(), true)
    );
    let (_, texts) = strip_scene(&runtime);
    assert_eq!(
        texts
            .iter()
            .filter(|text| text.starts_with("Waiting"))
            .collect::<Vec<_>>(),
        ["Waiting for your permission"],
        "{texts:?}"
    );
    assert!(
        texts.iter().any(|text| text == "Back") && texts.iter().any(|text| text == "Subagent"),
        "{texts:?}"
    );

    let mut element = view_at(&runtime, 360.0);
    let renderer = crate::app::tests::headless_renderer();
    let (mut tree, node) = laid_out(&mut element, &renderer, iced::Size::new(360.0, 720.0));
    let texts = operated(&mut element, &mut tree, &node, &renderer, Texts(Vec::new())).0;
    assert!(texts.iter().any(|text| text == "Back"), "{texts:?}");
    assert!(!texts.iter().any(|text| text == "Subagent"), "{texts:?}");
}

/// However long what a running subagent waits for, its name stays in view
/// beside it, and the state ends before the bar's Stop, which says so in
/// words at every width.
#[test]
fn a_waiting_subagents_name_stays_beside_a_long_state() {
    use iced::advanced::widget::Operation;
    struct Placed(Vec<(String, iced::Rectangle)>);
    impl Operation for Placed {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn text(&mut self, _: Option<&widget::Id>, bounds: iced::Rectangle, text: &str) {
            self.0.push((text.to_owned(), bounds));
        }
    }
    let (mut runtime, _handle) = frame_cost::live_runtime(&[]);
    Arc::make_mut(&mut runtime.snapshot)
        .capabilities
        .stop_subagent = true;
    let mut child = native_child_fixture();
    child.waiting = true;
    child.detail = "Waiting for your permission to run the whole test suite".into();
    // A first step gives it a start, so its time runs beside the state.
    let mut step = said("scout:0", chat::Role::Assistant, "Reading the logs");
    step.started_at = Some(1_000);
    child.items.push(Arc::new(step));
    runtime.selected_subagent = Some(child.id.clone());
    Arc::make_mut(&mut runtime.snapshot).subagents.push(child);
    let renderer = crate::app::tests::headless_renderer();
    for width in [300.0_f32, 380.0, 440.0, 520.0, 700.0] {
        let mut element = view_at(&runtime, width);
        let (mut tree, node) = laid_out(&mut element, &renderer, iced::Size::new(width, 720.0));
        let placed = operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            Placed(Vec::new()),
        )
        .0;
        let find = |wanted: &str| {
            placed
                .iter()
                .find(|(text, _)| text.starts_with(wanted))
                .map(|(_, bounds)| *bounds)
                .unwrap_or_else(|| panic!("{width}: no {wanted}: {placed:?}"))
        };
        let name = find("Scout");
        assert!(name.width >= 30.0, "{width}: {name:?} in {placed:?}");
        let state = find("Waiting for your permission");
        assert!(
            state.x >= name.x + name.width,
            "{width}: {state:?} after {name:?}"
        );
        // Stop says so in words at every width, apart from the composer's.
        let stop = find("Stop");
        assert!(
            state.x + state.width <= stop.x,
            "{width}: {state:?} before {stop:?}"
        );
    }
}

/// Unloaded history is space the scrollbar spans. Pages are fetched ahead of
/// the reader relative to the loaded window inside it, and a reader in the
/// space itself is somewhere the window has to move to (#3102).
#[test]
fn unloaded_history_space_places_the_reader_in_the_whole_conversation() {
    let unloaded = Unloaded {
        before: 10_000.0,
        after: 4_000.0,
    };
    // 6000 px of loaded window between the spaces, an 800 px viewport, its
    // halves meeting halfway down it.
    let kept = Kept {
        older_end: 13_000.0,
        newer_start: 13_000.0,
    };
    let at = |top: f32| {
        Scroll::new(top, 20_000.0, 800.0)
            .with_unloaded(unloaded)
            .with_kept(Some(kept))
    };
    assert_eq!(at(10_000.0).unseen(), None);
    assert!(at(10_000.0).prefetch_earlier());
    // Without the halves, as while the thumb is dragged, the window's edge
    // asks for nothing: the reader moves on into the space instead.
    assert!(!at(10_000.0).with_kept(None).prefetch_earlier());
    assert!(!at(10_000.0).prefetch_later());
    // Deep in the loaded window, nothing is fetched.
    assert!(!at(12_600.0).prefetch_earlier());
    assert!(!at(12_600.0).prefetch_later());
    assert!(at(15_200.0).prefetch_later());
    // Not at the scrollbar's ends, the reader is still at the window's.
    assert!(!at(10_000.0).at_top());
    assert_eq!(at(4_600.0).unseen(), Some(Unseen::Before(0.5)));
    assert_eq!(at(17_600.0).unseen(), Some(Unseen::After(0.5)));
    assert_eq!(at(0.0).unseen(), Some(Unseen::Before(0.04)));
}

/// The height given to unloaded items is what the loaded ones measured, and
/// it holds while the reader stays in one window.
#[test]
fn history_estimate_follows_the_measured_window_only_when_it_changes() {
    let first = HistoryEstimate::default().update((272, 128), 0.0);
    assert_eq!(first.per_item(), HistoryEstimate::DEFAULT);
    // Once the window is laid out, its measured height replaces the default.
    let measured = first.update((272, 128), 128.0 * 300.0);
    assert_eq!(measured.per_item(), 300.0);
    // Further layout of the same window does not move the estimate.
    assert_eq!(measured.update((272, 128), 128.0 * 500.0).per_item(), 300.0);
    // A new window is estimated from what the previous one measured.
    let slid = measured.update((208, 128), 128.0 * 250.0);
    assert_eq!(slid.per_item(), 250.0);
    let slid = slid.update((208, 128), 1.0);
    assert_eq!(
        slid.per_item(),
        250.0,
        "a measured window keeps its estimate"
    );
    // Each window measured is averaged in, so the space for history far
    // from the reader moves less with each window they read.
    let again = slid.update((144, 128), 128.0 * 350.0);
    assert_eq!(again.per_item(), 300.0);
    assert_eq!(again.update((80, 128), 128.0 * 300.0).per_item(), 300.0);
}

/// History counts items, where the window has a row for each part of a long
/// message. The window's items, the history after it, and where a reader
/// asked to land are all counted in items, not rows.
#[test]
fn history_counts_a_long_messages_parts_as_one_item() {
    let (mut runtime, _) = furnished_runtime();
    let part = |item: &str, index| {
        chat::TranscriptPart {
            item,
            index,
            layout: "text",
            fields: [(index * 10, index * 10 + 10), (0, 0)],
        }
        .id()
    };
    let rows = [
        // The window starts partway through a message.
        part("a", 2),
        part("a", 3),
        "b".to_owned(),
        "c".to_owned(),
        part("c", 1),
        part("c", 2),
        // A provider ID that happens to look like another item's part.
        part("z", 1),
        "d".to_owned(),
    ];
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.items = rows
        .iter()
        .map(|id| Arc::new(message(id, chat::Role::Assistant, "text", false, 0)))
        .collect();
    snapshot.has_later = true;
    snapshot.history = chat::HistoryExtent {
        before: 10,
        after: 20,
        unfetched: Some(0),
    };
    assert_eq!(runtime.window_items().collect::<Vec<_>>(), [0, 2, 3, 6, 7]);

    runtime.scroll_memory.land(13, 0.0);
    assert_eq!(runtime.landing_item(), Some(rows[6].as_str()));
    runtime.scroll_memory.land(14, 0.0);
    assert_eq!(runtime.landing_item(), Some("d"));
    runtime.scroll_memory.land(15, 0.0);
    assert_eq!(runtime.landing_item(), None, "past the window");

    let unloaded = runtime.unloaded_history();
    let window = 800.0;
    let content = unloaded.before + 6_000.0 + unloaded.after;
    // Just short of the end, the item beside the middle of the viewport, in
    // the last of the space after the window.
    let short = window / 2.0 + PAGE_REACH + 1.0;
    let Some(Sought::Cached { index, .. }) = runtime.history_index(
        Scroll::new(content - window - PAGE_REACH - 1.0, content, window).with_unloaded(unloaded),
    ) else {
        panic!("the end of the space after the window is cached");
    };
    let offset = ((1.0 - short / unloaded.after) * 20.0).floor() as u64;
    assert_eq!(index, 10 + 5 + offset, "counted after the window's items");
}

/// The ends of the space standing for unloaded history are the ends of the
/// conversation: a reader who drags the thumb to the top lands on its first
/// item at the top, rather than on the item an estimate puts beside the
/// middle of the viewport, and one who drags it to the bottom is at its
/// newest history.
#[test]
fn the_ends_of_unloaded_history_are_the_conversations_ends() {
    let (mut runtime, _) = furnished_runtime();
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.has_earlier = true;
    snapshot.has_later = true;
    snapshot.history = chat::HistoryExtent {
        before: 100,
        after: 100,
        unfetched: Some(0),
    };
    let unloaded = runtime.unloaded_history();
    let window = 800.0;
    let content = unloaded.before + 6_000.0 + unloaded.after;
    let at = |from_top: f32| {
        runtime.history_index(Scroll::new(from_top, content, window).with_unloaded(unloaded))
    };
    assert_eq!(at(0.0), Some(Sought::Start));
    // A fling that settles a few points short has arrived too.
    assert_eq!(at(PAGE_REACH), Some(Sought::Start));
    assert_eq!(
        runtime.history_start(),
        Sought::Cached { index: 0, at: 0.0 }
    );
    let Some(Sought::Cached { index, .. }) = at(PAGE_REACH + 1.0) else {
        panic!("short of the top, the reader is among the cached history");
    };
    assert!(index > 0, "the item beside the middle of the viewport");
    assert_eq!(at(content - window), Some(Sought::Latest));
    assert!(matches!(
        at(content - window - PAGE_REACH - 1.0),
        Some(Sought::Cached { .. })
    ));

    // History the provider still holds is where the conversation starts.
    Arc::make_mut(&mut runtime.snapshot).history.unfetched = Some(300);
    let unloaded = runtime.unloaded_history();
    let content = unloaded.before + 6_000.0 + unloaded.after;
    assert_eq!(
        runtime.history_index(Scroll::new(0.0, content, window).with_unloaded(unloaded)),
        Some(Sought::Start)
    );
    assert_eq!(runtime.history_start(), Sought::Unfetched);

    // An item or so either side stands for less space than half the
    // viewport, so at either end its middle is among the loaded rows; the
    // reader there has still reached the conversation's end.
    Arc::make_mut(&mut runtime.snapshot).history = chat::HistoryExtent {
        before: 1,
        after: 1,
        unfetched: Some(0),
    };
    let unloaded = runtime.unloaded_history();
    assert!(unloaded.before < window / 2.0 && unloaded.after < window / 2.0);
    let content = unloaded.before + 6_000.0 + unloaded.after;
    let at = |from_top: f32| {
        runtime.history_index(Scroll::new(from_top, content, window).with_unloaded(unloaded))
    };
    assert_eq!(at(0.0), Some(Sought::Start));
    assert_eq!(at(content - window), Some(Sought::Latest));
    assert_eq!(at(content / 2.0), None, "among the loaded rows");
}

/// The space before the window stands for the history the provider has not
/// handed over too, so the scrollbar spans the conversation from when it is
/// opened. A reader in that part of it is waiting for the provider; one in
/// the cached part is somewhere the window can move to straight away.
#[test]
fn unloaded_history_space_includes_what_the_provider_still_holds() {
    let (mut runtime, _) = furnished_runtime();
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.has_earlier = true;
    snapshot.history = chat::HistoryExtent {
        before: 100,
        after: 0,
        unfetched: Some(300),
    };
    let unloaded = runtime.unloaded_history();
    let per_item = HistoryEstimate::DEFAULT;
    assert!(
        (unloaded.before - 400.0 * per_item).abs() <= super::super::unloaded::height(1, per_item),
        "400 items' worth of space: {}",
        unloaded.before
    );
    assert_eq!(unloaded.after, 0.0);
    let window = 800.0;
    let content = unloaded.before + 6_000.0;
    let at = |middle: f32| {
        Scroll::new(middle * unloaded.before - window / 2.0, content, window)
            .with_unloaded(unloaded)
    };
    assert_eq!(runtime.history_index(at(0.5)), Some(Sought::Unfetched));
    let Some(Sought::Cached { index, .. }) = runtime.history_index(at(0.9)) else {
        panic!("the newest tenth of the space is cached");
    };
    assert!((58..=62).contains(&index), "{index}");
    assert_eq!(runtime.history_index(at(1.1)), None);

    // A provider that cannot tell how much it holds is shown by a control
    // to load it at the window's start, rather than by space of no size.
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.history = chat::HistoryExtent {
        before: 0,
        after: 0,
        unfetched: None,
    };
    assert_eq!(runtime.unloaded_history(), Unloaded::default());
}

/// A Stop already on its way is not offered again: the control says it is
/// stopping, and can't be pressed until the provider has taken it.
#[test]
fn a_stop_on_its_way_says_so_and_is_not_offered_again() {
    use iced::advanced::Layout;
    let renderer = crate::app::tests::headless_renderer();
    let (mut app, target, _handle) = mounted_chat(&[]);
    let snapshot = Arc::make_mut(&mut app.chat_runtime_mut(target).unwrap().snapshot);
    snapshot.ready = true;
    snapshot.busy = true;
    let stop = |app: &Cagents| {
        let mut element = view_at(chat_runtime(app, target.card), 960.0);
        let (tree, node) = laid_out(&mut element, &renderer, iced::Size::new(960.0, 900.0));
        let accessible = element.as_widget().a11y_nodes(
            Layout::new(&node),
            &tree,
            iced::mouse::Cursor::Unavailable,
        );
        a11y_nodes(&accessible)
            .map(|node| node.node())
            .filter(|node| node.role() == iced_accessibility::accesskit::Role::Button)
            .map(|node| {
                (
                    node.label().unwrap_or_default().to_owned(),
                    node.is_disabled(),
                )
            })
            .find(|(label, _)| label.starts_with("Stop the turn") || label == "Stopping…")
    };
    assert_eq!(stop(&app), Some(("Stop the turn".into(), false)));
    drop(app.handle_chat_ui(Action::Interrupt(target)));
    assert!(chat_runtime(&app, target.card).commands.stopping());
    assert_eq!(stop(&app), Some(("Stopping…".into(), true)));
    // Escape, which still reaches the handler, says the same at the composer.
    let sent = chat_runtime(&app, target.card).commands.iter().count();
    drop(app.handle_chat_ui(Action::Interrupt(target)));
    let runtime = chat_runtime(&app, target.card);
    // No second stop is asked for.
    assert_eq!(runtime.commands.iter().count(), sent);
    assert!(
        runtime
            .composer_note()
            .is_some_and(|note| note.ends_with("is already stopping this turn.")),
        "{:?}",
        runtime.composer_note()
    );
    assert_eq!(stop(&app), Some(("Stopping…".into(), true)));
    // Once that stop has gone, the note goes with it.
    drop(app.chat_runtime_mut(target).unwrap().commands.abandon());
    assert_eq!(chat_runtime(&app, target.card).composer_note(), None);
    drop(app.handle_chat_ui(Action::Interrupt(target)));
    let runtime = chat_runtime(&app, target.card);
    assert!(runtime.commands.stopping());
    assert_eq!(
        runtime.composer_note(),
        None,
        "a later stop has not been repeated"
    );
}

/// An agent's words start where the glyphs of the timeline's rows sit, so
/// its narration and lists and the work between them share one left edge
/// rather than two a few pixels apart.
#[test]
fn narration_starts_where_the_timeline_glyphs_do() {
    let ran = chat::Item {
        id: "ran".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Command {
            label: String::new(),
            command: "cargo check".into(),
            working_directory: String::new(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: None,
            output: String::new(),
        },
        at: None,
        started_at: None,
    };
    let items = [
        said("ask", chat::Role::User, "Make the charts available."),
        ran,
        said("note", chat::Role::Assistant, "The build passes."),
        said(
            "list",
            chat::Role::Assistant,
            "- Charts render\n- Reports post",
        ),
    ];
    let (runtime, _handle) = frame_cost::live_runtime(&items);
    let mut element = runtime.find_turn_view_for_test();
    let renderer = crate::app::tests::headless_renderer();
    let (mut tree, node) = laid_out(&mut element, &renderer, iced::Size::new(720.0, 2000.0));
    let texts = operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        PlacedTexts::default(),
    );
    let (_, row) = texts
        .0
        .iter()
        .find(|(text, _)| text == "Ran cargo check")
        .expect("the command's row");
    // The row's glyph leads its words by its own width and the row's gap.
    let glyph = row.x - f32::from(design::LEADING_ICON_SIZE) - step::GAP_S;
    let prose = operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        PlacedProse::default(),
    );
    let at = |words: &str| {
        prose
            .0
            .iter()
            .find(|(text, _)| text == words)
            .unwrap_or_else(|| panic!("{words:?} in {:?}", prose.0))
            .1
    };
    let note = at("The build passes.");
    assert!(
        (note.x - glyph).abs() < 0.5,
        "narration starts at {}, the row's glyph at {glyph}",
        note.x
    );
    // A list's items hang from their bullets, which stand inside that edge.
    let item = at("Charts render");
    assert!(item.x > glyph + 4.0, "{} against {glyph}", item.x);
    assert_eq!(item.x, at("Reports post").x);
}

fn plan_step(text: &str, status: chat::PlanState) -> chat::PlanStep {
    chat::PlanStep {
        text: text.into(),
        status,
    }
}

#[test]
fn the_step_in_hand_spins_only_while_the_agent_works_on_it() {
    use chat::PlanState::{Active, Done, Pending};
    assert_eq!(PlanMarker::of(Done, true), PlanMarker::Check);
    assert_eq!(PlanMarker::of(Done, false), PlanMarker::Check);
    assert_eq!(PlanMarker::of(Active, true), PlanMarker::Spinner);
    assert_eq!(PlanMarker::of(Active, false), PlanMarker::Pointer);
    assert_eq!(PlanMarker::of(Pending, true), PlanMarker::Ring);
    assert_eq!(PlanMarker::of(Pending, false), PlanMarker::Ring);

    let mut snapshot = chat::Snapshot::default();
    assert!(!snapshot.works_on_plan(), "an idle agent works on nothing");
    snapshot.busy = true;
    assert!(snapshot.works_on_plan());
    // A turn waiting on the reader is not at work on the step.
    snapshot.waiting = true;
    assert!(!snapshot.works_on_plan());
    snapshot.waiting = false;
    snapshot.requests.push(chat::Request {
        kind: chat::RequestKind::Approval,
        id: "approval".into(),
        title: "Run the command?".into(),
        description: String::new(),
        fields: vec![],
        actions: vec![],
        subject: None,
    });
    assert!(!snapshot.works_on_plan());
    snapshot.requests.clear();
    // Nor is a turn kept open only by its background commands.
    snapshot.detail = chat::WAITING_ON_BACKGROUND_WORK.into();
    assert!(!snapshot.works_on_plan());
}

/// A chat whose agent keeps `plan` in the turn under way.
fn planning(plan: &[chat::PlanStep]) -> (Cagents, Target) {
    let (mut app, target, _handle) = super::super::test_support::mounted_chat(&[]);
    let runtime = app.chat_runtime_mut(target).unwrap();
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.plan = plan.to_vec();
    snapshot.plan_turn = Some(snapshot.turn_generation);
    (app, target)
}

/// What is left leads, and what is done waits behind its count.
#[test]
fn the_plan_section_lists_what_is_left_and_folds_what_is_done() {
    use chat::PlanState::{Active, Done, Pending};
    let plan = [
        plan_step("Reproduce with 50 concurrent requests", Done),
        plan_step("Hold the token behind the refresh lock", Active),
        plan_step("Run the focused auth tests", Pending),
    ];
    let (mut app, target) = planning(&plan);
    let size = iced::Size::new(320.0, 1000.0);
    let listed = |app: &Cagents| {
        let mut said = texts(&mut app.chat_runtime(target).unwrap().plan_view(), size);
        said.retain(|text| !text.trim().is_empty());
        said
    };
    let left = [
        "Hold the token behind the refresh lock",
        "Run the focused auth tests",
    ];
    assert_eq!(listed(&app), [left[0], left[1], "1 done"]);

    drop(app.handle_chat_ui(Action::PlanFinished(target, true)));
    assert_eq!(
        listed(&app),
        [
            left[0],
            left[1],
            "1 done",
            "Reproduce with 50 concurrent requests"
        ]
    );
    assert!(Action::PlanFinished(target, true).is_from_reader());

    // A plan with nothing done yet has nothing to fold.
    let (app, target) = planning(&[plan_step("Reproduce", Pending)]);
    let said = texts(&mut app.chat_runtime(target).unwrap().plan_view(), size);
    assert!(!said.iter().any(|text| text.ends_with("done")), "{said:?}");
}

/// The plan leads a chat's inspector beneath its header, counted there, and
/// is gone with the plan. A subagent's transcript in the pane leaves the
/// inspector the conversation's.
#[test]
fn the_plan_leads_a_chats_inspector_while_there_is_one() {
    use crate::app::context_sections::{Section, tests::card_names};
    use chat::PlanState::{Active, Done};
    let (mut app, target) = planning(&[plan_step("Reproduce", Done), plan_step("Fix", Active)]);
    let card = target.card;
    assert_eq!(
        app.context_section_order(card)[..2],
        [Section::Environment, Section::Plan]
    );
    let names = card_names(&app, card);
    assert!(
        names
            .iter()
            .any(|name| name == "Plan section, expanded, 1 of 2 steps done"),
        "{names:?}"
    );
    assert!(
        names.iter().any(|name| name == "1 finished step, hidden"),
        "{names:?}"
    );
    app.chat_runtime_mut(target).unwrap().selected_subagent = Some("child".into());
    assert!(app.context_section_order(card).contains(&Section::Plan));

    let runtime = app.chat_runtime_mut(target).unwrap();
    Arc::make_mut(&mut runtime.snapshot).plan.clear();
    assert!(!app.context_section_order(card).contains(&Section::Plan));
}

/// The closed inspector says the step in hand, or the next one, until none
/// is left.
#[test]
fn a_closed_inspector_says_the_step_in_hand_until_the_plan_is_done() {
    use crate::app::pane_inspector::PlanSign;
    use chat::PlanState::{Active, Done, Pending};
    let sign = |plan: &[chat::PlanStep]| {
        let (app, target) = planning(plan);
        app.chat_runtime(target).unwrap().plan_sign()
    };
    let says = |done, of, step: &str| {
        Some(PlanSign {
            done,
            of,
            step: step.into(),
        })
    };
    let (reproduce, fix) = ("Reproduce", "Fix");
    assert_eq!(
        sign(&[plan_step(reproduce, Pending), plan_step(fix, Active)]),
        says(0, 2, fix)
    );
    assert_eq!(
        sign(&[plan_step(reproduce, Done), plan_step(fix, Pending)]),
        says(1, 2, fix)
    );
    assert_eq!(
        sign(&[plan_step(reproduce, Done), plan_step(fix, Done)]),
        None
    );
    assert_eq!(sign(&[]), None);
}

#[test]
fn a_pending_plan_step_centers_its_ring_in_the_icon_column() {
    use chat::PlanState::{Active, Done, Pending};
    use cosmic::iced::advanced::Layout;

    let renderer = crate::app::tests::headless_renderer();
    let plan = [
        plan_step("Reproduce with 50 concurrent requests", Done),
        plan_step("Hold the token behind the refresh lock", Active),
        plan_step("Run the focused auth tests", Pending),
    ];
    for step in &plan {
        let mut row = plan_step_row(step, false);
        let (_tree, node) = laid_out(&mut row, &renderer, iced::Size::new(320.0, 1000.0));
        assert!((node.size().height - design::DENSE_ROW_HEIGHT).abs() < 0.5);
        let cells = Layout::new(&node).children().next().expect("the row");
        let slot = cells.children().next().expect("the marker's slot");
        let text = cells.children().nth(1).expect("the text");
        assert!((text.bounds().x - design::list::label_offset()).abs() < 0.5);
        if step.status == Pending {
            let ring = slot.children().next().expect("the ring").bounds();
            assert!((ring.width - PENDING_RING).abs() < 0.5);
            assert!((ring.height - PENDING_RING).abs() < 0.5);
            assert!((ring.center_x() - slot.bounds().center_x()).abs() < 0.5);
            assert!((ring.center_y() - slot.bounds().center_y()).abs() < 0.5);
        }
    }
}

#[test]
fn a_long_plan_step_wraps_within_two_lines() {
    use chat::PlanState::{Done, Pending};
    let long = "Move every caller of the old token cache onto the refresh lock, then \
                remove the cache, its eviction timer, the metrics it reported and the \
                configuration that sized it, in every service that still reads it";
    let renderer = crate::app::tests::headless_renderer();
    let height = |step: &chat::PlanStep| {
        let mut row = plan_step_row(step, false);
        laid_out(&mut row, &renderer, iced::Size::new(240.0, 1000.0))
            .1
            .size()
            .height
    };
    let one = height(&plan_step("Short", Pending));
    for status in [Pending, Done] {
        let extra = height(&plan_step(long, status)) - one;
        assert!(
            (extra - design::LINE_BODY).abs() < 1.0,
            "a long step takes exactly one more line, took {extra}"
        );
    }
}

/// The finished steps of a plan stay as the reader left them while it goes
/// on, and fold again once another plan takes its place.
#[test]
fn another_plan_folds_its_finished_steps_again() {
    use chat::PlanState::{Active, Done, Pending};
    let (mut runtime, _handle) = prepared_runtime_for_test(&[]);
    let mut first = (*runtime.snapshot).clone();
    first.turn_generation = 1;
    first.plan_turn = Some(1);
    first.plan = vec![
        plan_step("Reproduce", Done),
        plan_step("Hold the token", Active),
        plan_step("Run the tests", Pending),
    ];
    runtime.install_snapshot(Arc::new(first.clone()), None);
    runtime.plan_finished_shown = true;

    let mut progress = first.clone();
    progress.plan[1].status = Done;
    progress.plan[2].status = Active;
    runtime.install_snapshot(Arc::new(progress), None);
    assert!(runtime.plan_finished_shown, "the same plan goes on");

    let mut fresh = first;
    fresh.turn_generation = 2;
    fresh.plan_turn = Some(2);
    fresh.plan = vec![
        plan_step("Audit rate-limit notices", Done),
        plan_step("Capture screenshots", Pending),
    ];
    runtime.install_snapshot(Arc::new(fresh), None);
    assert!(!runtime.plan_finished_shown, "another plan");
}

#[test]
fn assistant_prose_reserves_no_dead_footer_space_and_has_symmetric_tool_spacing() {
    let tool = |id: &str| chat::Item {
        id: id.into(),
        role: chat::Role::Assistant,
        content: ItemContent::Command {
            label: String::new(),
            command: "git status".into(),
            working_directory: "/project".into(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: Some(2_000),
            output: "clean".into(),
        },
        started_at: Some(1_000),
        at: Some(3_000),
    };
    let prose = chat::Item {
        id: "mid-prose".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Text {
            text: "The report arrived; extracting it.".into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
        started_at: Some(4_000),
        at: Some(4_000),
    };
    let (runtime, _handle) = frame_cost::live_runtime(&[tool("c1"), prose, tool("c2")]);
    let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
    let mut rows = VirtualRows::new();
    for turn in runtime.turns.iter() {
        runtime.push_turn_rows(&mut rows, turn, 640.0, settings, true);
    }
    // Extract the spacer heights between rows: c1 -> gap -> prose -> gap -> c2.
    let gaps: Vec<f32> = rows
        .children
        .iter()
        .filter(|row| row.aliases.is_empty())
        .map(|row| row.estimate)
        .collect();
    // The room for their actions beneath, and as much above.
    assert_eq!(gaps, vec![step::GAP_L, step::GAP_L]);
}

#[test]
fn compaction_notice_renders_as_structural_divider_with_block_rhythm() {
    let compacted = chat::Item {
        id: "compact-1".into(),
        role: chat::Role::System,
        content: ItemContent::Delivery {
            kind: chat::DeliveryKind::Notice,
            from: String::new(),
            sender: String::new(),
            summary: "Context compacted".into(),
            body: "Compacted summary of earlier turns.".into(),
        },
        started_at: Some(1_000),
        at: Some(1_000),
    };
    assert!(chat::is_compacted_notice(&compacted.content));
    assert_eq!(
        Rhythm::of(&compacted, turn::Slot::Commentary, false),
        Rhythm::Block
    );
    let (runtime, _handle) = frame_cost::live_runtime(&[compacted.clone()]);
    let cached = &runtime.cache["compact-1"];
    let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
    let mut element = runtime.step_view(&compacted, cached, settings);
    let said = texts(&mut element, iced::Size::new(640.0, 200.0));
    assert!(
        said.iter().any(|text| text == "Context compacted"),
        "expected compaction divider label in {said:?}"
    );
}

#[test]
fn succeeded_edits_appear_once_as_canonical_edit_cards_and_never_as_patch_blocks() {
    let read = chat::Item {
        id: "r1".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Command {
            label: ".worktrees/demo/packages/worker/src/handlers/discover-pages.ts".into(),
            command: "cat discover-pages.ts".into(),
            working_directory: "/project".into(),
            action: chat::CommandAction::Read,
            status: chat::ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: Some(1_000),
            output: "export const x = 1;".into(),
        },
        started_at: Some(1_000),
        at: Some(2_000),
    };
    let edit = chat::Item {
        id: "e1".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Changes {
            changes: vec![chat::FileChange {
                path: "/project/.worktrees/demo/packages/worker/src/handlers/discover-pages.ts"
                    .into(),
                kind: chat::ChangeKind::Updated,
                diff: "@@ -1,1 +1,2 @@\n export const x = 1;\n+export const y = 2;\n".into(),
                lines: chat::LineOrigin::default(),
                patch_too_large: false,
            }],
            status: chat::ToolStatus::Succeeded,
        },
        started_at: Some(2_000),
        at: Some(4_000),
    };
    let cmd = chat::Item {
        id: "c1".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Command {
            label: String::new(),
            command: "npm test".into(),
            working_directory: "/project".into(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: Some(3_000),
            output: "ok".into(),
        },
        started_at: Some(4_000),
        at: Some(7_000),
    };
    let (mut runtime, _handle) = frame_cost::live_runtime(&[read, edit.clone(), cmd]);
    runtime.tool_groups_expanded = true;
    let turn = &runtime.turns[0];
    // The strip contains only the non-carded step (Read); the edit lives
    // solely in TurnPart::Edits with zero duplication.
    let strip_steps = runtime.strip_steps(turn);
    assert_eq!(strip_steps.len(), 1);
    assert!(
        strip_steps
            .iter()
            .all(|placed| runtime.snapshot.items[placed.index].id != "e1")
    );
    assert!(runtime.turn_has_edits(turn));
    // The command ran after the edit, so its row is drawn beneath the card.
    let mut drawn = Vec::new();
    for turn in runtime.turns.iter() {
        runtime.for_each_turn_part(turn, |placement| {
            if let Placement::Row(part, _) = placement {
                drawn.push((runtime.turn_part_first(turn, part), part));
            }
        });
    }
    assert_eq!(
        drawn,
        [
            (0, TurnPart::Steps),
            (1, TurnPart::Edits),
            (2, TurnPart::Steps)
        ]
    );
    // Even if `step_detail` is rendered for an ItemContent::Changes item,
    // the deleted plain-code-block "Patch" renderer is gone.
    let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
    let mut detail = runtime.step_detail(&edit, &runtime.cache["e1"], settings);
    let said = texts(&mut detail, iced::Size::new(640.0, 400.0));
    assert!(
        !said.iter().any(|text| text == "Patch"),
        "old Patch code-block renderer must not exist: {said:?}"
    );
    assert!(
        said.iter().any(|text| text.contains("discover-pages.ts")),
        "canonical edit card must render file path: {said:?}"
    );

    // A turn with ONLY succeeded edits renders solely TurnPart::Edits (no
    // redundant TurnPart::Steps wrapper row above the diff card).
    let (edit_only, _handle2) = frame_cost::live_runtime(&[edit]);
    let mut parts = Vec::new();
    edit_only.for_each_turn_part(&edit_only.turns[0], |placement| {
        if let Placement::Row(part, _) = placement {
            parts.push(part);
        }
    });
    assert_eq!(parts, vec![TurnPart::Edits]);
}

/// What the agent answers a turn with, whose thoughts are then its steps'.
fn answer(text: &str) -> chat::Item {
    chat::Item {
        id: "answer".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Text {
            text: text.into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
        started_at: Some(9_000),
        at: Some(9_000),
    }
}

/// A window of a chat may end on a thought mid-turn, which then stays among
/// its steps: the turn has not ended there.
#[test]
fn only_a_turn_at_rest_shows_the_thought_it_ended_on_beneath_its_steps() {
    let item = |id: &str, content| chat::Item {
        id: id.into(),
        role: chat::Role::Assistant,
        content,
        started_at: Some(1_000),
        at: Some(2_000),
    };
    let ran = || ItemContent::Tool {
        name: "Bash".into(),
        input: "{}".into(),
        output: String::new(),
        status: chat::ToolStatus::Succeeded,
    };
    let (mut runtime, _handle) = frame_cost::live_runtime(&[
        item("c1", ran()),
        item("c2", ran()),
        item(
            "t1",
            ItemContent::Text {
                text: "It was the cache.".into(),
                thinking: true,
                phase: chat::Phase::Final,
            },
        ),
    ]);
    for (busy, has_later, steps) in [
        (false, false, 2),
        (true, false, 3),
        (false, true, 3),
        (true, true, 3),
        (false, false, 2),
    ] {
        let mut next = (*runtime.snapshot).clone();
        next.busy = busy;
        next.has_later = has_later;
        next.generation += 1;
        runtime.install_snapshot(Arc::new(next), None);
        let turn = &runtime.turns[0];
        assert_eq!(
            (turn.steps.len(), turn.prose.len()),
            (steps, 3 - steps),
            "busy: {busy}, has_later: {has_later}"
        );
    }
}

#[test]
fn edit_only_turn_with_thinking_preserves_thoughts_and_live_spinner() {
    let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
    let make_thought = |id: &str, text: &str, streaming: bool| chat::Item {
        id: id.into(),
        role: chat::Role::Assistant,
        content: ItemContent::Text {
            text: text.into(),
            thinking: true,
            phase: chat::Phase::default(),
        },
        started_at: Some(1_000),
        at: (!streaming).then_some(3_000),
    };
    let make_edit = |id: &str| chat::Item {
        id: id.into(),
        role: chat::Role::Assistant,
        content: ItemContent::Changes {
            changes: vec![chat::FileChange {
                path: "/project/src/lib.rs".into(),
                kind: chat::ChangeKind::Updated,
                diff: "@@ -1,1 +1,2 @@\n pub fn a() {}\n+pub fn b() {}\n".into(),
                lines: chat::LineOrigin::default(),
                patch_too_large: false,
            }],
            status: chat::ToolStatus::Succeeded,
        },
        started_at: Some(3_000),
        at: Some(4_000),
    };

    // Case 1: [Thought, Edit] — thought must stay placed and render directly
    // via `text_view` (never dropped into Unplaced or routed to `step_row`).
    let (rt1, _h1) = frame_cost::live_runtime(&[
        make_thought("t1", "Checking the return type before patching", false),
        make_edit("e1"),
    ]);
    let mut parts = Vec::new();
    let mut unplaced = Vec::new();
    rt1.for_each_turn_part(&rt1.turns[0], |placement| match placement {
        Placement::Row(part, _) => parts.push(part),
        Placement::Unplaced(item) | Placement::Folded(item) => unplaced.push(item.id.clone()),
    });
    assert_eq!(parts, vec![TurnPart::Steps, TurnPart::Edits]);
    assert!(
        unplaced.is_empty(),
        "thought must not be unplaced: {unplaced:?}"
    );
    assert!(rt1.steps_shown(&rt1.turns[0]));
    assert!(rt1.lone_step(&rt1.turns[0]).is_none());
    let mut view1 = rt1.turn_part_view(&rt1.turns[0], TurnPart::Steps, settings);
    let said1 = texts(&mut view1, iced::Size::new(640.0, 200.0));
    assert!(
        said1
            .iter()
            .any(|text| text.contains("Checking the return type before patching")),
        "expected thought headline in {said1:?}"
    );

    // Case 2: [Edit, Thought(streaming)] while busy — the live thinking row
    // stays visible so the active turn never looks frozen/idle.
    let (mut rt2, _h2) = frame_cost::live_runtime(&[
        make_edit("e2"),
        make_thought("t2", "Verifying callers after the edit", true),
    ]);
    let mut snap = (*rt2.snapshot).clone();
    snap.busy = true;
    rt2.snapshot = std::sync::Arc::new(snap);
    rt2.regroup();
    let mut parts2 = Vec::new();
    rt2.for_each_turn_part(&rt2.turns[0], |placement| {
        if let Placement::Row(part, _) = placement {
            parts2.push(part);
        }
    });
    assert_eq!(parts2, vec![TurnPart::Steps, TurnPart::Edits]);
    let mut view2 = rt2.turn_part_view(&rt2.turns[0], TurnPart::Steps, settings);
    let said2 = texts(&mut view2, iced::Size::new(640.0, 200.0));
    assert!(
        said2
            .iter()
            .any(|text| text.contains("Verifying callers after the edit")),
        "expected streaming thought in {said2:?}"
    );

    // Case 3: [Thought1, Edit, Thought2] — both thoughts render directly
    // without an empty-title tool-group strip wrapper.
    let (rt3, _h3) = frame_cost::live_runtime(&[
        make_thought("t3a", "First thought before edit", false),
        make_edit("e3"),
        make_thought("t3b", "Second thought after edit", false),
        answer("Patched it."),
    ]);
    let mut view3 = rt3.turn_part_view(&rt3.turns[0], TurnPart::Steps, settings);
    let said3 = texts(&mut view3, iced::Size::new(640.0, 200.0));
    assert!(
        said3
            .iter()
            .any(|text| text.contains("First thought before edit")),
        "expected first thought in {said3:?}"
    );
    assert!(
        said3
            .iter()
            .any(|text| text.contains("Second thought after edit")),
        "expected second thought in {said3:?}"
    );
}

#[test]
fn single_command_with_surrounding_thoughts_renders_flat_without_duplicate_strip() {
    let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
    let prompt = chat::Item {
        id: "u1".into(),
        role: chat::Role::User,
        content: ItemContent::Text {
            text: "Check channel and repo status".into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
        started_at: Some(0),
        at: Some(0),
    };
    let thought1 = chat::Item {
        id: "t1".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Text {
            text: "Checking the channel and repository status first.".into(),
            thinking: true,
            phase: chat::Phase::Commentary,
        },
        started_at: Some(1_000),
        at: Some(6_000),
    };
    let cmd = chat::Item {
        id: "c1".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Command {
            label: String::new(),
            command:
                "cagents ls --channel 2>&1 | grep -v WARN | head -20; git status --short | head -30"
                    .into(),
            working_directory: "/project".into(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: Some(1_500),
            output: "M crates/cagents-ui/src/app/chat_ui/step.rs\n".into(),
        },
        started_at: Some(6_000),
        at: Some(7_500),
    };
    let thought2 = chat::Item {
        id: "t2".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Text {
            text: "Another agent is optimizing speed in this same checkout.".into(),
            thinking: true,
            phase: chat::Phase::Commentary,
        },
        started_at: Some(7_500),
        at: Some(8_500),
    };
    let (runtime, _handle) = frame_cost::live_runtime(&[
        prompt,
        thought1,
        cmd,
        thought2,
        answer("The checkout is shared."),
    ]);
    let target = runtime.target;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));

    let runtime = app.chat_runtime(target).unwrap();
    let turn = &runtime.turns[0];
    assert!(runtime.flat_steps(turn));
    assert!(runtime.steps_shown(turn));
    assert!(!runtime.strip_stands_for_step(turn));
    assert_eq!(
        runtime.steps_row_estimate(turn),
        3.0 * timeline_row() + 2.0 * step::GAP_XS
    );

    let mut view = runtime.turn_part_view(turn, TurnPart::Steps, settings);
    let said = texts(&mut view, iced::Size::new(800.0, 400.0));
    let cmd_lines: Vec<_> = said
        .iter()
        .filter(|text| text.contains("cagents ls --channel"))
        .collect();
    assert_eq!(
        cmd_lines.len(),
        1,
        "single command must appear exactly once with no duplicate outer strip header: {said:?}"
    );
    let t1_at = said
        .iter()
        .position(|text| text.contains("Checking the channel and repository status first."))
        .unwrap_or_else(|| panic!("missing leading thought: {said:?}"));
    let cmd_at = said
        .iter()
        .position(|text| text.contains("cagents ls --channel"))
        .unwrap_or_else(|| panic!("missing command row: {said:?}"));
    let t2_at = said
        .iter()
        .position(|text| text.contains("Another agent is optimizing speed"))
        .unwrap_or_else(|| panic!("missing trailing thought: {said:?}"));
    assert!(
        t1_at < cmd_at && cmd_at < t2_at,
        "rows must render in chronological order: {said:?}"
    );
    assert!(
        !said
            .iter()
            .any(|text| text == "Command" || text == "Output"),
        "command detail stays collapsed until clicked: {said:?}"
    );

    // One click on the command row opens its output directly — no outer group
    // toggle needed.
    drop(app.handle_chat_ui(Action::Toggle(target, "c1".into())));
    let runtime = app.chat_runtime(target).unwrap();
    assert!(runtime.item_expanded("c1"));
    let mut expanded_view = runtime.turn_part_view(&runtime.turns[0], TurnPart::Steps, settings);
    let expanded_said = texts(&mut expanded_view, iced::Size::new(800.0, 600.0));
    assert!(
        expanded_said.iter().any(|text| text == "Command")
            && expanded_said.iter().any(|text| text == "Output"),
        "1-click toggle must expand command and output surfaces directly: {expanded_said:?}"
    );
    let ran_headers: Vec<_> = expanded_said
        .iter()
        .filter(|text| text.starts_with("Ran cagents ls --channel"))
        .collect();
    assert_eq!(
        ran_headers.len(),
        1,
        "expanded command must still have no duplicate outer header: {expanded_said:?}"
    );
}

#[test]
fn single_work_step_with_thoughts_across_tools_edits_pauses_and_failures_renders_flat() {
    let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
    let make_thought = |id: &str, text: &str, start: u64, end: u64| chat::Item {
        id: id.into(),
        role: chat::Role::Assistant,
        content: ItemContent::Text {
            text: text.into(),
            thinking: true,
            phase: chat::Phase::Commentary,
        },
        started_at: Some(start),
        at: Some(end),
    };
    let read = chat::Item {
        id: "r1".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Tool {
            name: "Read".into(),
            input: r#"{"file_path":"/project/src/app.rs"}"#.into(),
            output: "fn main() {}".into(),
            status: chat::ToolStatus::Succeeded,
        },
        started_at: Some(3_000),
        at: Some(4_000),
    };
    let edit = chat::Item {
        id: "e1".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Changes {
            changes: vec![chat::FileChange {
                path: "/project/src/app.rs".into(),
                kind: chat::ChangeKind::Updated,
                diff: "@@ -1,1 +1,2 @@\n fn main() {}\n+fn helper() {}\n".into(),
                lines: chat::LineOrigin::default(),
                patch_too_large: false,
            }],
            status: chat::ToolStatus::Succeeded,
        },
        started_at: Some(4_000),
        at: Some(5_000),
    };

    // Case A: Thought + Read + carded Edit + Thought leaves 1 strip work step
    // (Read) + 2 thoughts -> renders flat, no outer wrapper strip.
    let (rt, _h) = frame_cost::live_runtime(&[
        make_thought("t1", "Inspecting app.rs before editing", 1_000, 3_000),
        read.clone(),
        edit,
        make_thought("t2", "Verified the edit compiles cleanly", 5_000, 6_000),
        answer("Added the helper."),
    ]);
    let turn = &rt.turns[0];
    assert!(rt.flat_steps(turn));
    assert!(rt.steps_shown(turn));
    let mut view = rt.turn_part_view(turn, TurnPart::Steps, settings);
    let said = texts(&mut view, iced::Size::new(640.0, 400.0));
    let read_lines: Vec<_> = said.iter().filter(|text| *text == "src/app.rs").collect();
    assert_eq!(
        read_lines.len(),
        1,
        "lone Read beside carded edit must appear once, flat: {said:?}"
    );
    assert!(
        said.iter()
            .any(|text| text.contains("Inspecting app.rs before editing"))
            && said
                .iter()
                .any(|text| text.contains("Verified the edit compiles cleanly")),
        "both thoughts must render flat: {said:?}"
    );

    // Case B: Command + hidden-thinking pause (5s) + visible Thought renders in
    // exact chronological order: Command, "Thought for 5s", Thought.
    let cmd = chat::Item {
        id: "c1".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Command {
            label: String::new(),
            command: "cargo check".into(),
            working_directory: "/project".into(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: Some(1_000),
            output: "ok".into(),
        },
        started_at: Some(1_000),
        at: Some(2_000),
    };
    let hidden_pause = chat::Item {
        id: "p1".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Text {
            text: String::new(),
            thinking: true,
            phase: chat::Phase::Commentary,
        },
        started_at: Some(2_000),
        at: Some(7_000),
    };
    let (rt_pause, _h_pause) = frame_cost::live_runtime(&[
        cmd,
        hidden_pause,
        make_thought("t3", "Summarizing check results", 7_000, 8_000),
        answer("It builds."),
    ]);
    let turn_pause = &rt_pause.turns[0];
    assert!(rt_pause.flat_steps(turn_pause));
    assert_eq!(
        rt_pause.steps_row_estimate(turn_pause),
        3.0 * timeline_row() + 2.0 * step::GAP_XS
    );
    let mut pause_view = rt_pause.turn_part_view(turn_pause, TurnPart::Steps, settings);
    let pause_said = texts(&mut pause_view, iced::Size::new(640.0, 400.0));
    let c_at = pause_said
        .iter()
        .position(|text| text.contains("cargo check"))
        .unwrap_or_else(|| panic!("missing command: {pause_said:?}"));
    let p_at = pause_said
        .iter()
        .position(|text| text == "Thought for 5s")
        .unwrap_or_else(|| panic!("missing pause line: {pause_said:?}"));
    let t_at = pause_said
        .iter()
        .position(|text| text.contains("Summarizing check results"))
        .unwrap_or_else(|| panic!("missing trailing thought: {pause_said:?}"));
    assert!(
        c_at < p_at && p_at < t_at,
        "hidden pause must stay chronologically between command and trailing thought: {pause_said:?}"
    );
}

#[test]
fn two_work_steps_with_thoughts_still_group_under_collapsible_strip() {
    let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
    let make_thought = |id: &str, text: &str, start: u64, end: u64| chat::Item {
        id: id.into(),
        role: chat::Role::Assistant,
        content: ItemContent::Text {
            text: text.into(),
            thinking: true,
            phase: chat::Phase::Commentary,
        },
        started_at: Some(start),
        at: Some(end),
    };
    let make_cmd = |id: &str, command: &str, start: u64, end: u64| chat::Item {
        id: id.into(),
        role: chat::Role::Assistant,
        content: ItemContent::Command {
            label: String::new(),
            command: command.into(),
            working_directory: "/project".into(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: Some(end - start),
            output: "ok".into(),
        },
        started_at: Some(start),
        at: Some(end),
    };
    let (mut runtime, _handle) = frame_cost::live_runtime(&[
        make_thought("t1", "Planning the first check", 1_000, 2_000),
        make_cmd("c1", "cargo test alpha", 2_000, 3_000),
        make_thought("t2", "Now checking beta", 3_000, 4_000),
        make_cmd("c2", "cargo test beta", 4_000, 5_000),
    ]);
    let turn = &runtime.turns[0];
    assert!(!runtime.flat_steps(turn));
    assert!(!runtime.steps_shown(turn));
    assert_eq!(runtime.steps_row_estimate(turn), timeline_row());

    let mut collapsed = runtime.turn_part_view(turn, TurnPart::Steps, settings);
    let collapsed_said = texts(&mut collapsed, iced::Size::new(640.0, 400.0));
    assert!(
        collapsed_said.iter().any(|text| text == "Ran 2 commands"),
        "expected grouped summary header: {collapsed_said:?}"
    );
    assert!(
        !collapsed_said
            .iter()
            .any(|text| text.contains("Planning the first check")),
        "thoughts stay hidden inside closed 2-step group: {collapsed_said:?}"
    );

    // Expanding the group reveals both thoughts and both commands in order.
    let key = runtime.turns[0].key.clone();
    runtime.opened.edit().insert(key, true);
    assert!(runtime.steps_shown(&runtime.turns[0]));
    let mut expanded = runtime.turn_part_view(&runtime.turns[0], TurnPart::Steps, settings);
    let expanded_said = texts(&mut expanded, iced::Size::new(640.0, 500.0));
    assert!(
        expanded_said.iter().any(|text| text == "Ran 2 commands"),
        "expanded group keeps its header: {expanded_said:?}"
    );
    assert!(
        expanded_said
            .iter()
            .any(|text| text.contains("Planning the first check"))
            && expanded_said
                .iter()
                .any(|text| text.contains("cargo test alpha"))
            && expanded_said
                .iter()
                .any(|text| text.contains("Now checking beta"))
            && expanded_said
                .iter()
                .any(|text| text.contains("cargo test beta")),
        "expanded 2-step group lists both thoughts and commands: {expanded_said:?}"
    );
}

#[test]
fn flat_single_step_with_thought_carries_open_state_when_second_step_arrives() {
    let prompt = chat::Item {
        id: "u1".into(),
        role: chat::Role::User,
        content: ItemContent::Text {
            text: "Run checks".into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
        started_at: Some(0),
        at: Some(0),
    };
    let thought = chat::Item {
        id: "t1".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Text {
            text: "Checking first target".into(),
            thinking: true,
            phase: chat::Phase::Commentary,
        },
        started_at: Some(1_000),
        at: Some(2_000),
    };
    let cmd1 = chat::Item {
        id: "c1".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Command {
            label: String::new(),
            command: "cargo test one".into(),
            working_directory: "/project".into(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: Some(1_000),
            output: "passed 1".into(),
        },
        started_at: Some(2_000),
        at: Some(3_000),
    };
    let cmd2 = chat::Item {
        id: "c2".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Command {
            label: String::new(),
            command: "cargo test two".into(),
            working_directory: "/project".into(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: Some(1_000),
            output: "passed 2".into(),
        },
        started_at: Some(3_000),
        at: Some(4_000),
    };
    let (runtime, handle) = frame_cost::live_runtime(&[prompt, thought, cmd1]);
    let target = runtime.target;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));

    // Expand the lone command while the turn is flat (thought + 1 command).
    assert!(
        app.chat_runtime(target)
            .unwrap()
            .flat_steps(&app.chat_runtime(target).unwrap().turns[0])
    );
    drop(app.handle_chat_ui(Action::Toggle(target, "c1".into())));
    assert!(app.chat_runtime(target).unwrap().item_expanded("c1"));
    assert!(
        app.chat_runtime(target)
            .unwrap()
            .group_open(&app.chat_runtime(target).unwrap().turns[0]),
        "opening a row in a flat turn records group_open for streaming growth"
    );

    // When a second work step arrives and turns it into a 2-command group strip,
    // the strip stays open over the command the reader was inspecting.
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.items.push(Arc::new(cmd2));
    handle.publish_delta_snapshot_for_test(snapshot);
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.refresh();
    preparation::drain_fixture(runtime);
    assert!(!runtime.flat_steps(&runtime.turns[0]));
    assert!(runtime.group_open(&runtime.turns[0]));
    assert!(runtime.steps_shown(&runtime.turns[0]));
    assert!(runtime.item_expanded("c1"));
}

/// A command Claude is still writing after an edit has no row until it is
/// whole. The closing line says work is under way meanwhile, and leaves that
/// to the row once there is one.
#[test]
fn the_closing_line_spins_for_a_command_with_no_row_yet() {
    let item = |id: &str, content| chat::Item {
        id: id.into(),
        role: chat::Role::Assistant,
        content,
        started_at: None,
        at: None,
    };
    let edit = item(
        "e1",
        ItemContent::Changes {
            changes: vec![chat::FileChange {
                path: "/project/src/a.rs".into(),
                kind: chat::ChangeKind::Updated,
                diff: "@@ -1,1 +1,2 @@\n fn a() {}\n+fn b() {}\n".into(),
                lines: chat::LineOrigin::default(),
                patch_too_large: false,
            }],
            status: chat::ToolStatus::Succeeded,
        },
    );
    let (mut runtime, handle) = frame_cost::live_runtime(&[edit]);
    for (written, directory, groups) in [("", "", 1), ("mak", "", 1), ("make", "/project", 2)] {
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.generation += 1;
        snapshot.busy = true;
        snapshot.items.truncate(1);
        snapshot.items.push(Arc::new(item(
            "c1",
            ItemContent::Command {
                label: String::new(),
                command: written.into(),
                working_directory: directory.into(),
                action: chat::CommandAction::Run,
                status: chat::ToolStatus::Running,
                exit_code: None,
                duration_ms: None,
                output: String::new(),
            },
        )));
        handle.publish_delta_snapshot_for_test(snapshot);
        runtime.refresh();
        preparation::drain_fixture(&mut runtime);
        assert_eq!(runtime.turns.len(), groups, "{written}");
        assert_eq!(runtime.work_shown(None), groups == 2, "{written}");
        let (glyph, label) = runtime
            .timeline_activity(false, None)
            .expect("the agent is working");
        let spins = runtime
            .closing_line(glyph, label, false, None)
            .is_some_and(|(lead, _)| lead == TurnStateGlyph::Spinner);
        assert_eq!(spins, groups == 1, "{written}");
    }
}

#[test]
fn flat_single_finished_command_with_streaming_trailing_thought_renders_flat_and_live() {
    let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
    let prompt = chat::Item {
        id: "u1".into(),
        role: chat::Role::User,
        content: ItemContent::Text {
            text: "Inspect status".into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
        started_at: Some(0),
        at: Some(0),
    };
    let thought1 = chat::Item {
        id: "t1".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Text {
            text: "Checking repository state".into(),
            thinking: true,
            phase: chat::Phase::Commentary,
        },
        started_at: Some(1_000),
        at: Some(2_000),
    };
    let cmd = chat::Item {
        id: "c1".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Command {
            label: String::new(),
            command: "git status --short".into(),
            working_directory: "/project".into(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: Some(1_000),
            output: "M src/lib.rs\n".into(),
        },
        started_at: Some(2_000),
        at: Some(3_000),
    };
    let thought2 = chat::Item {
        id: "t2".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Text {
            text: "Reviewing the modified files now".into(),
            thinking: true,
            phase: chat::Phase::Commentary,
        },
        started_at: Some(3_000),
        at: None,
    };
    let (mut runtime, handle) = frame_cost::live_runtime(&[prompt, thought1, cmd, thought2]);
    let mut snap = (*handle.snapshot()).clone();
    snap.generation += 1;
    snap.busy = true;
    handle.publish_delta_snapshot_for_test(snap);
    runtime.refresh();
    preparation::drain_fixture(&mut runtime);

    let turn = &runtime.turns[0];
    assert!(turn.running);
    assert!(runtime.flat_steps(turn));
    assert!(runtime.steps_shown(turn));
    assert!(runtime.work_shown(None));

    let mut view = runtime.turn_part_view(turn, TurnPart::Steps, settings);
    let said = texts(&mut view, iced::Size::new(640.0, 400.0));
    let cmd_lines: Vec<_> = said
        .iter()
        .filter(|text| text.contains("git status --short"))
        .collect();
    assert_eq!(
        cmd_lines.len(),
        1,
        "command must appear once flat while trailing thought streams: {said:?}"
    );
    assert!(
        said.iter()
            .any(|text| text.contains("Reviewing the modified files now")),
        "streaming trailing thought must be visible flat: {said:?}"
    );
}

#[test]
fn a_message_without_a_summary_previews_what_it_says() {
    use chat::DeliveryKind::*;
    let body = "Update from the review. Findings:\n\n- No implementation bugs.\n- The gate tracks **critic** error.";
    let content = ItemContent::Delivery {
        kind: Message,
        from: "Coordinate the gate study".into(),
        sender: "1a2b3c4d".into(),
        summary: String::new(),
        body: body.into(),
    };
    let preview = super::super::coordination::delivery_preview(&content);
    assert_eq!(
        preview.as_deref(),
        Some(
            "Update from the review. Findings: • No implementation bugs. • The gate tracks critic error."
        )
    );
    let preview = preview.as_deref();
    let line = |title: &str, summary: &str, body: &str| {
        delivery_message_line(Message, title, summary, body, preview)
    };
    let Some(disclosure::Headline::Line { text, kept }) =
        line("Message from Coordinate the gate study", "", body)
    else {
        panic!("a message row previews its body");
    };
    assert_eq!(kept, "Message from Coordinate the gate study");
    assert_eq!(
        text,
        "Message from Coordinate the gate study: Update from the review. Findings: • No implementation bugs. • The gate tracks critic error."
    );
    // A long name gives way as a sent message's recipient does.
    let long = format!("Message from {}", "Gate study ".repeat(6));
    let Some(disclosure::Headline::Line { kept, .. }) = line(&long, "", body) else {
        panic!("a long sender's row previews too");
    };
    assert!(kept.chars().count() <= "Message from ".len() + 33, "{kept}");
    // A summary the body repeats is no summary.
    assert!(line("Message from tester", body, body).is_some());
    // A summary the sender wrote already follows the name.
    assert!(line("Message from tester: CI is down", "CI is down", body).is_none());
    assert!(
        delivery_message_line(Report, "Agent \"Review\" finished", "", body, preview).is_none()
    );
    // An agent's report reads as a message does: whom it is from, then
    // what it reported (#7787).
    let report = ItemContent::Delivery {
        kind: Report,
        from: String::new(),
        sender: "thread-a".into(),
        summary: String::new(),
        body: body.into(),
    };
    let reported = super::super::coordination::delivery_preview(&report);
    assert_eq!(reported.as_deref(), preview);
    let Some(disclosure::Headline::Line { text, kept }) =
        delivery_message_line(Report, "Report from Arendt", "", body, reported.as_deref())
    else {
        panic!("a report row previews its body");
    };
    assert_eq!(kept, "Report from Arendt");
    assert_eq!(
        text,
        "Report from Arendt: Update from the review. Findings: • No implementation bugs. • The gate tracks critic error."
    );
    assert!(delivery_message_line(Message, "Message from tester", "", "  ", None).is_none());
    let blank = ItemContent::Delivery {
        kind: Message,
        from: "tester".into(),
        sender: String::new(),
        summary: String::new(),
        body: "  \n".into(),
    };
    assert_eq!(super::super::coordination::delivery_preview(&blank), None);
}

#[test]
fn only_a_cagents_sender_opens_as_a_session() {
    use chat::DeliveryKind::*;
    assert_eq!(
        delivery_sender_session(Message, "1a2b3c4d"),
        Some("1a2b3c4d")
    );
    // A Claude teammate's task ID, a name, a report's agent and a batch.
    assert_eq!(delivery_sender_session(Message, "a1892b93e88999a7d"), None);
    assert_eq!(delivery_sender_session(Message, "tester12"), None);
    assert_eq!(delivery_sender_session(Report, "1a2b3c4d"), None);
    assert_eq!(delivery_sender_session(Message, ""), None);
    // A session on another computer is not one this computer opens.
    assert_eq!(
        delivery_sender_session(Message, "1a2b3c4d on nvidia desktop"),
        None
    );
}

/// The × is white on its dark disc whatever the theme's own icon color is.
#[test]
fn an_attachments_close_shows_in_every_theme() {
    use iced::advanced::renderer::Headless;
    use iced::runtime::user_interface::{Cache, UserInterface};
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    for theme in [cosmic::Theme::light(), cosmic::Theme::dark()] {
        let mut renderer = crate::app::tests::headless_renderer();
        let side = ATTACHMENT_CLOSE as u32;
        let close = attachment_close(Some(action(Action::RemoveAttachment(
            target,
            0,
            Removal::Pointer,
        ))));
        let mut ui = UserInterface::build(
            close,
            iced::Size::new(ATTACHMENT_CLOSE, ATTACHMENT_CLOSE),
            Cache::new(),
            &mut renderer,
        );
        ui.draw(
            &mut renderer,
            &theme,
            &iced::advanced::renderer::Style::default(),
            iced::mouse::Cursor::Unavailable,
        );
        let pixels = renderer.screenshot(iced::Size::new(side, side), 1.0, iced::Color::BLACK);
        assert!(
            pixels
                .chunks(4)
                .any(|pixel| pixel[..3].iter().all(|part| *part > 160)),
            "the × can't be seen, in a dark theme: {}",
            theme.cosmic().is_dark
        );
    }
}

/// The permissions popover centers above its trigger chip (or the blocked-
/// permissions notice when no mode chip is shown) instead of the full-width
/// footer, and falls back to the footer when neither or both toggles exist.
#[test]
fn permissions_popover_anchors_to_its_trigger_and_falls_back_to_footer() {
    use super::super::{PERMISSION_PICKER_CONTROL, PERMISSION_RESOLVE_CONTROL};
    use iced::advanced::widget::{
        Operation,
        operation::{Focusable, Scrollable},
    };
    use iced::advanced::{Layout, layout, widget::Tree};

    struct FindControl {
        id: widget::Id,
        rect: Option<iced::Rectangle>,
    }
    impl Operation for FindControl {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: iced::Rectangle,
            _: &mut dyn Focusable,
        ) {
            if id == Some(&self.id) {
                self.rect = Some(bounds);
            }
        }
    }

    struct FindScrollable {
        id: widget::Id,
        rect: Option<iced::Rectangle>,
    }
    impl Operation for FindScrollable {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn scrollable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: iced::Rectangle,
            _: iced::Rectangle,
            _: iced::Vector,
            _: &mut dyn Scrollable,
        ) {
            if id == Some(&self.id) {
                self.rect = Some(bounds);
            }
        }
    }

    let measure_overlay = |runtime: &Runtime, width: f32, control: Option<&str>| {
        let renderer = crate::app::tests::headless_renderer();
        let shortcuts = crate::settings::KeyboardShortcuts::default();
        let mut element = view_with(runtime, &shortcuts, width);
        let mut tree = Tree::new(element.as_widget());
        let viewport = iced::Rectangle::with_size(iced::Size::new(width, 900.0));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, viewport.size()),
        );
        let trigger = control.map(|role| {
            operated(
                &mut element,
                &mut tree,
                &node,
                &renderer,
                FindControl {
                    id: card_control_id(runtime.target.card, role),
                    rect: None,
                },
            )
            .rect
            .unwrap_or_else(|| panic!("{role} should be mounted"))
        });
        let mut overlay = element
            .as_widget_mut()
            .overlay(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &viewport,
                iced::Vector::ZERO,
            )
            .expect("open permissions popover draws an overlay");
        let popup_node = overlay.as_overlay_mut().layout(&renderer, viewport.size());
        let mut found = FindScrollable {
            id: card_control_id(runtime.target.card, "chat-permissions-scroll"),
            rect: None,
        };
        overlay
            .as_overlay_mut()
            .operate(Layout::new(&popup_node), &renderer, &mut found);
        let scroll = found
            .rect
            .expect("permissions popover scroll area should be laid out");
        (trigger, scroll)
    };

    // Normal mode chip (no blocked notice): centers on the permissions chip,
    // not the middle of the wide footer.
    let (mut runtime, _handle) = furnished_runtime();
    runtime.permission_picker = true;
    let (trigger, scroll) = measure_overlay(&runtime, 1200.0, Some(PERMISSION_PICKER_CONTROL));
    let trigger = trigger.unwrap();
    assert!(
        (scroll.center_x() - trigger.center_x()).abs() <= 1.5,
        "popover should center on its trigger chip: scroll={scroll:?}, trigger={trigger:?}"
    );
    assert!(
        scroll.center_x() > 600.0 + 100.0,
        "popover should sit over the trailing chip rather than the footer's center: {scroll:?}"
    );

    // Narrower viewport: clamps cleanly inside the pane while still covering
    // the trigger.
    let (narrow_trigger, narrow_scroll) =
        measure_overlay(&runtime, 720.0, Some(PERMISSION_PICKER_CONTROL));
    let narrow_trigger = narrow_trigger.unwrap();
    assert!(
        narrow_scroll.x >= design::BORDER_WIDTH - 0.5
            && narrow_scroll.x + narrow_scroll.width + design::BORDER_WIDTH <= 720.5,
        "clamped popover should stay inside the pane: {narrow_scroll:?}"
    );
    assert!(
        narrow_scroll.x <= narrow_trigger.center_x()
            && narrow_trigger.center_x() <= narrow_scroll.x + narrow_scroll.width,
        "clamped popover should still span its trigger: {narrow_scroll:?} vs {narrow_trigger:?}"
    );

    // No mode chip, only blocked notice: centers on the resolve notice.
    let (mut resolve_only, _handle) = furnished_runtime();
    resolve_only.permission_picker = true;
    let snapshot = Arc::make_mut(&mut resolve_only.snapshot);
    snapshot.capabilities.permission_modes.clear();
    snapshot.permission_denials.push(chat::PermissionDenial {
        tool_use_id: "toolu_1".into(),
        tool_name: "Bash".into(),
        tool_input: None,
        reason: "Not allowed".into(),
        reason_type: None,
        agent_id: None,
    });
    let (resolve, resolve_scroll) =
        measure_overlay(&resolve_only, 1200.0, Some(PERMISSION_RESOLVE_CONTROL));
    let resolve = resolve.unwrap();
    assert!(
        (resolve_scroll.center_x() - resolve.center_x()).abs() <= 1.5,
        "popover should center on the resolve notice when no mode chip exists: {resolve_scroll:?} vs {resolve:?}"
    );

    // No mode chip and no blocked notice: still opens via the footer fallback.
    let (mut fallback, _handle) = furnished_runtime();
    fallback.permission_picker = true;
    Arc::make_mut(&mut fallback.snapshot)
        .capabilities
        .permission_modes
        .clear();
    let (_, fallback_scroll) = measure_overlay(&fallback, 1200.0, None);
    assert!(fallback_scroll.width > 0.0 && fallback_scroll.height > 0.0);
}

/// Only the model picker has a short enough caption to share the action row.
#[test]
fn default_footer_keeps_model_action_inline_and_stacks_permission_action() {
    use super::super::make_default::{DefaultPart, Press};
    use iced::advanced::widget::{Operation, operation::Focusable};

    struct FindButton {
        id: widget::Id,
        rect: Option<iced::Rectangle>,
    }
    impl Operation for FindButton {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: iced::Rectangle,
            _: &mut dyn Focusable,
        ) {
            if id == Some(&self.id) {
                self.rect = Some(bounds);
            }
        }
    }

    let renderer = crate::app::tests::headless_renderer();
    let target = Target {
        card: CardId::new(),
        generation: 0,
    };
    let button_id = card_control_id(target.card, "chat-make-default");

    for (width, part, caption_text) in [
        (
            design::MODEL_POPUP_WIDTH,
            DefaultPart::Model,
            "New chats · Last used",
        ),
        (
            design::PERMISSIONS_POPOVER_WIDTH
                - 2.0 * (crate::ui_controls::SCROLLING_FRAME - space::XS),
            DefaultPart::PermissionMode,
            "New Claude Code chats start with what you used last.",
        ),
    ] {
        let mut footer = DefaultFooter {
            part,
            text: caption_text.into(),
            warns: false,
            press: Some(Press::Make),
        }
        .view(target);
        let (mut tree, node) = laid_out(&mut footer, &renderer, iced::Size::new(width, 200.0));
        let texts = operated(
            &mut footer,
            &mut tree,
            &node,
            &renderer,
            PlacedTexts(vec![]),
        )
        .0;
        let caption = texts
            .iter()
            .find(|(text, _)| text == caption_text)
            .map(|(_, rect)| *rect)
            .expect("footer caption should be laid out");
        let button = operated(
            &mut footer,
            &mut tree,
            &node,
            &renderer,
            FindButton {
                id: button_id.clone(),
                rect: None,
            },
        )
        .rect
        .expect("Make default button should be laid out");
        assert!(
            caption.height <= design::LINE_CAPTION + 1.0,
            "caption should stay on one line at {width}px: {caption:?}"
        );
        if part == DefaultPart::Model {
            assert!(button.x >= caption.x + caption.width);
            assert!(
                button.y <= caption.y && button.y + button.height >= caption.y + caption.height
            );
            continue;
        }
        assert!(
            button.y >= caption.y + caption.height,
            "action should sit beneath the caption: button={button:?}, caption={caption:?}"
        );
        assert_eq!(button.x, design::POPOVER_ROW_INSET_X);
    }

    // Quiet Remove default aligns its label with the caption while keeping its
    // outdented hit target inside the popover inset.
    let mut remove = DefaultFooter {
        part: DefaultPart::PermissionMode,
        text: "Default for new Claude Code chats\nAsk before edits".into(),
        warns: false,
        press: Some(Press::Remove),
    }
    .view(target);
    let (mut tree, node) = laid_out(&mut remove, &renderer, iced::Size::new(364.0, 200.0));
    let texts = operated(
        &mut remove,
        &mut tree,
        &node,
        &renderer,
        PlacedTexts(vec![]),
    )
    .0;
    let label = texts
        .iter()
        .find(|(text, _)| text == "Remove default")
        .map(|(_, rect)| *rect)
        .expect("Remove default label should be laid out");
    let button = operated(
        &mut remove,
        &mut tree,
        &node,
        &renderer,
        FindButton {
            id: button_id,
            rect: None,
        },
    )
    .rect
    .expect("Remove default button should be laid out");
    assert!(
        button.x >= 0.0,
        "outdented button should stay in bounds: {button:?}"
    );
    assert!(
        (label.x - design::POPOVER_ROW_INSET_X).abs() <= 0.5,
        "Remove default label should align with the caption: {label:?}"
    );
}

/// A queued message says it waits for the question above it, and a turn that
/// waits for one cagents can't show says so, with Stop.
#[test]
fn antigravity_says_what_a_queued_message_waits_for() {
    use iced::advanced::{Layout, mouse};

    const ABOVE: &str = "Waiting for your answer above";
    const UNSHOWN: &str =
        "Antigravity is waiting for an answer cagents can't show. Stop it, then send your message.";
    let mut runtime = Runtime::draft(
        Target {
            card: CardId::new(),
            generation: 0,
        },
        chat::Session {
            id: crate::model::TerminalId::new(),
            launch: chat::Launch {
                provider: Provider::Antigravity,
                recipe: crate::model::LaunchRecipe::shell(PathBuf::from("/unused")).unwrap(),
                session_id: None,
                draft_model: None,
            },
            proof: None,
            terminal: None,
            owned_codex_listener: None,
            native_continuity: chat::NativeContinuity::ReconnectOnly,
        },
        Snapshot::default(),
        true,
        crate::settings::SyntaxTheme::default(),
    );
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.busy = true;
    snapshot.waiting = true;
    snapshot.capabilities.queue = true;
    snapshot.queued_messages = vec![chat::QueuedMessage::new(
        "q1".into(),
        "Check the tests next.".into(),
    )];
    snapshot.requests.push(chat::Request {
        kind: chat::RequestKind::Question,
        id: "req-1".into(),
        title: "Choose an option".into(),
        description: String::new(),
        fields: vec![],
        actions: vec![],
        subject: None,
    });
    let renderer = crate::app::tests::headless_renderer();
    let size = iced::Size::new(600.0, 800.0);
    let shown = |runtime: &Runtime| {
        let (_, names) = queue_shown(runtime, 900.0);
        let notice = runtime.unshown_answer_notice(false);
        let notice = notice.map_or_else(Vec::new, |mut notice| texts(&mut notice, size));
        (names, notice)
    };
    let (queue, notice) = shown(&runtime);
    assert!(
        queue.iter().any(|name| name.starts_with(ABOVE)),
        "{queue:?}"
    );
    assert!(notice.is_empty(), "{notice:?}");

    Arc::make_mut(&mut runtime.snapshot).requests.clear();
    let (queue, notice) = shown(&runtime);
    assert!(
        !queue.iter().any(|name| name.starts_with(ABOVE)),
        "{queue:?}"
    );
    assert!(notice.iter().any(|text| text == UNSHOWN), "{notice:?}");
    let mut notice = runtime.unshown_answer_notice(false).unwrap();
    let (mut tree, node) = laid_out(&mut notice, &renderer, size);
    let accessible =
        notice
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    let stop = button_bounds(&accessible, "Stop Antigravity").unwrap();
    let mut messages = vec![];
    click(
        &mut notice,
        &mut tree,
        Layout::new(&node),
        &renderer,
        mouse::Cursor::Available(centre(stop)),
        &iced::Rectangle::with_size(size),
        &mut messages,
    );
    assert!(
        matches!(
            messages.as_slice(),
            [Message::ChatUi(Action::Interrupt(target))] if *target == runtime.target
        ),
        "{messages:?}"
    );
    drop(notice);

    Arc::make_mut(&mut runtime.snapshot).waiting = false;
    assert!(runtime.unshown_answer_notice(false).is_none());
}
