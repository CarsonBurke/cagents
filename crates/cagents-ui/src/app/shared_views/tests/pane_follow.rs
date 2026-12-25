//! A pane another client moves out of the channel this window shows: the
//! window follows the pane it was showing, and otherwise says where it went.
use super::*;
use crate::app::pane_follow;
use crate::app::workspace_model_sync::{EdgeChanges, ModelUpdate};
use crate::workspace_model::delta::{EditEffects, ViewChanges, ViewRevision};

/// Two shared channels of one project, "Drafts" showing `moved` and `stays`
/// with `focus` focused, and an empty "Release notes".
fn two_panes(focus: usize) -> (Cagents, ChannelId, ChannelId, [Pane; 2]) {
    let (mut app, source, destination, moved) = fixture();
    let mut stays = moved.clone();
    stays.id = CardId::new();
    stays.title = "notes".into();
    if let CardKind::Browser(browser) = &mut stays.kind {
        browser.id = BrowserId::new();
    }
    let project = app.durable.channels[0].project_id;
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "repo".into(),
        "/repo/.git".into(),
        vec![crate::sidebar::SidebarWorktree::from_durable(
            crate::model::WorktreeId::new(),
            "/repo".into(),
            None,
        )],
        vec![],
    ));
    for (id, title) in [(source, "Drafts"), (destination, "Release notes")] {
        Arc::make_mut(&mut app.durable)
            .channels
            .iter_mut()
            .find(|channel| channel.id == id)
            .unwrap()
            .title = title.into();
        app.workspace_model
            .channels
            .iter_mut()
            .find(|channel| channel.id == id)
            .unwrap()
            .title = title.into();
    }
    let mut source_view = View::empty(source);
    source_view.revision = 3;
    source_view.panes = vec![moved.clone(), stays.clone()];
    let mut destination_view = View::empty(destination);
    destination_view.revision = 5;
    app.workspace_model.views = vec![source_view, destination_view];
    drop(app.reconcile_shared_views());
    drop(app.navigate_to_channel(source));
    let panes = [moved, stays];
    drop(app.focus_workspace_card(panes[focus].id));
    assert_eq!(app.durable.active_channel, Some(source));
    assert_eq!(app.workspace.focused(), Some(panes[focus].id));
    (app, source, destination, panes)
}

/// The edge another client's transfer of `card` publishes.
fn transfer_edge(
    app: &Cagents,
    card: CardId,
    source: ChannelId,
    destination: ChannelId,
    operation: uuid::Uuid,
) -> ModelUpdate {
    transfer_over(
        app.workspace_model.identity,
        app.workspace_model.sequence + 1,
        app.workspace_model.views.clone(),
        card,
        source,
        destination,
        operation,
    )
    .0
}

/// The edge a transfer of `card` publishes at `sequence` over `views`, and
/// the views it leaves.
fn transfer_over(
    identity: uuid::Uuid,
    sequence: u64,
    mut views: Vec<View>,
    card: CardId,
    source: ChannelId,
    destination: ChannelId,
    operation: uuid::Uuid,
) -> (ModelUpdate, Vec<View>) {
    let (source, destination) = (Scope::Channel(source), Scope::Channel(destination));
    let before = views
        .iter()
        .map(|view| (view.scope.clone(), view.revision))
        .collect::<Vec<_>>();
    let expected = before
        .iter()
        .find(|(scope, _)| *scope == source)
        .map(|(_, revision)| *revision)
        .unwrap();
    views::transfer(&mut views, &source, card, &destination, None).unwrap();
    for view in &mut views {
        view.revision += 1;
    }
    let edge = ModelUpdate::Changed {
        sequence,
        edit: ModelEdit::ChangeView {
            scope: source.clone(),
            expected_revision: expected,
            operation,
            change: Change::Transfer {
                id: card,
                destination,
                before: None,
            },
        },
        changes: EdgeChanges {
            identity: Some(identity),
            effects: EditEffects {
                views: before
                    .into_iter()
                    .map(|(scope, revision)| ViewRevision {
                        scope,
                        before: Some(revision),
                        after: Some(revision + 1),
                    })
                    .collect(),
                ..Default::default()
            },
            views: ViewChanges {
                sequence,
                views: views.clone(),
                ..Default::default()
            },
        },
    };
    (edge, views)
}

/// Delivers `updates` as one run, as the observer stream does when they
/// queued together while the window was busy; otherwise one at a time.
fn deliver(app: &mut Cagents, updates: Vec<ModelUpdate>, run: bool) {
    if !run {
        for update in updates {
            drop(app.update(Message::WorkspaceModelObserved(Box::new(update))));
        }
        return;
    }
    let (sender, receiver) = async_channel::unbounded();
    app.workspace_model_rx = receiver;
    let mut updates = updates.into_iter();
    let first = updates.next().expect("a run has a first update");
    for update in updates {
        sender.send_blocking(update).unwrap();
    }
    drop(app.update(Message::WorkspaceModelArrived(
        crate::app::ingress::Arrival::detached(first),
    )));
    assert!(
        app.workspace_model_rx.is_empty(),
        "the update drains its run"
    );
}

fn holds(app: &Cagents, channel: ChannelId, card: CardId) -> bool {
    channels_holding(&app.durable.channels, card).any(|held| held.id == channel)
}

fn notice(app: &Cagents) -> Option<&str> {
    app.notices
        .recent()
        .find(|entry| entry.notice.key == Some(crate::app::NoticeKey::PaneMoved))
        .map(|entry| entry.notice.message.as_str())
}

#[test]
fn a_window_follows_the_pane_it_was_showing_and_can_go_back() {
    let (mut app, source, destination, [moved, stays]) = two_panes(0);
    let edge = transfer_edge(&app, moved.id, source, destination, uuid::Uuid::new_v4());
    drop(app.update(Message::WorkspaceModelObserved(Box::new(edge))));

    assert!(holds(&app, destination, moved.id));
    assert_eq!(app.durable.active_channel, Some(destination));
    assert_eq!(app.workspace.focused(), Some(moved.id));
    assert_eq!(notice(&app), Some("Moved to Release notes"));

    drop(app.update(Message::MovedPane(pane_follow::Action::GoBack)));
    assert_eq!(app.durable.active_channel, Some(source));
    assert!(holds(&app, source, stays.id));
    let focused = app.workspace.focused().unwrap();
    assert!(holds(&app, source, focused), "focus is on what stayed");
    assert_eq!(notice(&app), None);
}

/// Another client moves or closes the pane in front while someone types in the
/// sidebar's search, and what they type goes on there.
#[test]
fn a_pane_moved_or_closed_elsewhere_leaves_the_keyboard_where_it_is() {
    use crate::app::tests::Keyboard;

    for closed in [false, true] {
        let (mut app, source, destination, [moved, stays]) = two_panes(0);
        let edge = transfer_edge(&app, moved.id, source, destination, uuid::Uuid::new_v4());
        let mut window = Keyboard::new(&mut app);
        window.update(Message::FocusProjectSearch);
        let changed = if closed {
            let view = &mut window.app.workspace_model.views[0];
            view.revision += 1;
            view.apply(&Change::Remove { id: moved.id }).unwrap();
            window.app.reconcile_shared_views()
        } else {
            window
                .app
                .update(Message::WorkspaceModelObserved(Box::new(edge)))
        };
        window.run_operations(changed);
        assert_eq!(
            window.app.workspace.focused(),
            Some(if closed { stays.id } else { moved.id })
        );
        assert_eq!(
            window.focused(),
            Some(crate::sidebar::search_focus_id()),
            "closed: {closed}"
        );
    }
}

/// Has `view` list `panes`, and retires every other it had: one that is only
/// absent from the list stays open in the strip.
fn replace_panes(view: &mut View, panes: Vec<Pane>) {
    let revision = view.revision + 1;
    let gone: Vec<_> = view
        .panes
        .iter()
        .map(|pane| pane.id)
        .filter(|id| panes.iter().all(|pane| pane.id != *id))
        .collect();
    for id in gone {
        view.apply(&Change::Remove { id }).unwrap();
    }
    view.panes = panes;
    view.revision = revision;
}

/// As [`two_panes`] with the first in front, and in place of the other a new
/// chat, or else a running terminal.
fn beside(
    chat: bool,
    directory: &std::path::Path,
) -> (Cagents, ChannelId, ChannelId, CardId, CardId) {
    let (mut app, source, destination, [front, mut next]) = two_panes(0);
    if chat {
        drop(app.new_native_chat(crate::agent::Provider::Claude, Some("/repo".into())));
        let card = app.workspace.focused().unwrap();
        next = Pane::from_card(app.card_state(card).unwrap(), None).unwrap();
        app.shared_views.pending.clear();
    } else {
        next.id = CardId::new();
        next.kind = moving_terminal_kind();
    }
    let view = &mut app.workspace_model.views[0];
    let shown = view.panes[0].clone();
    replace_panes(view, vec![shown, next.clone()]);
    drop(app.reconcile_shared_views());
    if let CardKind::Terminal(session) = &next.kind {
        let surface = crate::app::tests::unconnected_surface(directory, session.id);
        app.cards.insert(next.id, CardRuntime::Terminal(surface));
    }
    drop(app.focus_workspace_card(front.id));
    drop(app.workspace.resize_viewport(1600.0));
    // Or no terminal takes keys.
    app.refresh_ui.focused = true;
    assert_eq!(app.workspace.order().count(), 2);
    assert_eq!(app.workspace.focused(), Some(front.id));
    (app, source, destination, front.id, next.id)
}

/// The person moves the pane in front to another channel. That is their own
/// change, so the pane beside it has the keyboard as soon as it is in front,
/// whichever of the registry's two answers comes first.
#[test]
fn a_pane_moved_from_here_gives_the_next_one_the_keyboard() {
    use crate::app::tests::Keyboard;

    let directory = tempfile::tempdir().unwrap();
    for (chat, receipt_first) in [(true, false), (true, true), (false, false), (false, true)] {
        let (mut app, source, destination, front, next) = beside(chat, directory.path());
        let operation = ask_to_move(&mut app, front, destination);
        let mut answer = transfer_edge(&app, front, source, destination, operation);
        if receipt_first {
            let ModelUpdate::Changed {
                sequence,
                edit,
                changes,
            } = answer
            else {
                unreachable!()
            };
            answer = ModelUpdate::Committed {
                receipt: crate::workspace_model::delta::EditReceipt {
                    identity: app.workspace_model.identity,
                    sequence,
                    effects: changes.effects,
                },
                edit,
                views: changes.views,
            };
        }
        let mut window = Keyboard::new(&mut app);
        window.press(cosmic::iced::keyboard::key::Named::Shift);
        let tab = window.app.card_header_widget_id(front);
        window.focus(&tab);
        let moved = window
            .app
            .update(Message::WorkspaceModelObserved(Box::new(answer)));
        window.run_operations(moved);
        assert_eq!(window.app.workspace.focused(), Some(next));
        assert!(
            !window.app.landed_on(next),
            "chat: {chat}, receipt first: {receipt_first}"
        );
        assert_eq!(
            window.focused(),
            Some(window.app.card_keyboard_focus(next)),
            "chat: {chat}, receipt first: {receipt_first}"
        );
    }
}

/// Another window closes the pane being typed in. What is typed next was for
/// that pane, so the keyboard waits on the tab of the one beside it until the
/// typing pauses, and goes to its chat or terminal then.
#[test]
fn a_pane_closed_elsewhere_has_the_keyboard_wait_on_the_next_tab() {
    use crate::app::{keyboard_focus::LandingEvent, tests::Keyboard};

    let directory = tempfile::tempdir().unwrap();
    for chat in [true, false] {
        let (mut app, _, _, front, next) = beside(chat, directory.path());
        let mut window = Keyboard::new(&mut app);
        window.press(cosmic::iced::keyboard::key::Named::Shift);
        let tab = window.app.card_header_widget_id(front);
        window.focus(&tab);
        let view = &mut window.app.workspace_model.views[0];
        view.revision += 1;
        view.apply(&Change::Remove { id: front }).unwrap();
        let closed = window.app.reconcile_shared_views();
        window.run_operations(closed);
        assert_eq!(window.app.workspace.focused(), Some(next));
        assert!(window.app.landed_on(next), "chat: {chat}");
        let tab = window.app.card_header_widget_id(next);
        assert_eq!(window.focused(), Some(tab), "chat: {chat}");
        let (messages, heard) = window.deliver_letter("x");
        assert!(matches!(heard, Message::KeyEvent { captured: true, .. }));
        assert!(
            messages.iter().any(|message| matches!(
                message,
                Message::Landing(LandingEvent::Typed(card)) if *card == next
            )),
            "the tab took the letter, chat: {chat}"
        );

        let paused = window.app.pause_typing();
        let handed_on = window.app.update(paused);
        window.run_operations(handed_on);
        assert_eq!(
            window.focused(),
            Some(window.app.card_keyboard_focus(next)),
            "chat: {chat}"
        );
    }
}

/// A new running terminal as a pane shaped like `pane`.
fn terminal_like(pane: &Pane) -> Pane {
    Pane {
        id: CardId::new(),
        kind: moving_terminal_kind(),
        ..pane.clone()
    }
}

/// Gives each terminal in `panes` a screen that takes what is typed.
fn attach_terminals(app: &mut Cagents, panes: &[&Pane], directory: &std::path::Path) {
    // Or no terminal takes keys.
    app.refresh_ui.focused = true;
    for pane in panes {
        if let CardKind::Terminal(session) = &pane.kind {
            let surface = crate::app::tests::unconnected_surface(directory, session.id);
            app.cards.insert(pane.id, CardRuntime::Terminal(surface));
        }
    }
}

/// "Drafts" showing one pane, a chat or else a running terminal, and "Release
/// notes" with one of the other kind.
fn alone(
    chat: bool,
    directory: &std::path::Path,
) -> (Cagents, ChannelId, ChannelId, CardId, CardId) {
    let (mut app, source, destination, _, talk) = beside(true, directory);
    let conversation = app.workspace_model.views[0].panes[1].clone();
    assert_eq!(conversation.id, talk);
    let terminal = terminal_like(&conversation);
    let (lone, next) = if chat {
        (conversation, terminal)
    } else {
        let edge = transfer_edge(&app, talk, source, destination, uuid::Uuid::new_v4());
        drop(app.update(Message::WorkspaceModelObserved(Box::new(edge))));
        assert!(holds(&app, destination, talk));
        // As after a complete model, or the panes taken out below would stay
        // until an edit says where they went.
        app.shared_views.view_sequences.clear();
        (terminal, conversation)
    };
    for (channel, pane) in [(source, &lone), (destination, &next)] {
        let scope = Scope::Channel(channel);
        let view = app
            .workspace_model
            .views
            .iter_mut()
            .find(|view| view.scope == scope)
            .unwrap();
        replace_panes(view, vec![pane.clone()]);
    }
    drop(app.reconcile_shared_views());
    attach_terminals(&mut app, &[&lone, &next], directory);
    drop(app.focus_workspace_card(lone.id));
    // The panes that made way for these were lost here too.
    drop(app.update(Message::Landing(
        crate::app::keyboard_focus::LandingEvent::Pressed,
    )));
    assert_eq!(app.durable.active_channel, Some(source));
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), [lone.id]);
    assert_eq!(app.workspace.focused(), Some(lone.id));
    assert!(holds(&app, destination, next.id));
    assert!(!app.has_landing());
    (app, source, destination, lone.id, next.id)
}

/// The edge another window's close of `card` in `channel` publishes.
fn closed_edge(app: &Cagents, channel: ChannelId, card: CardId) -> ModelUpdate {
    let scope = Scope::Channel(channel);
    let sequence = app.workspace_model.sequence + 1;
    let change = Change::Remove { id: card };
    let mut view = app
        .workspace_model
        .views
        .iter()
        .find(|view| view.scope == scope)
        .unwrap()
        .clone();
    let before = view.revision;
    view.apply(&change).unwrap();
    view.revision = before + 1;
    ModelUpdate::Changed {
        sequence,
        edit: ModelEdit::ChangeView {
            scope: scope.clone(),
            expected_revision: before,
            operation: uuid::Uuid::new_v4(),
            change,
        },
        changes: EdgeChanges {
            identity: Some(app.workspace_model.identity),
            effects: EditEffects {
                views: vec![ViewRevision {
                    scope,
                    before: Some(before),
                    after: Some(before + 1),
                }],
                closed: vec![card],
                ..Default::default()
            },
            views: ViewChanges {
                sequence,
                views: vec![view],
                ..Default::default()
            },
        },
    }
}

/// The edge that takes away `channel`, which another window's close emptied.
fn retired_edge(app: &Cagents, channel: ChannelId) -> ModelUpdate {
    let scope = Scope::Channel(channel);
    let sequence = app.workspace_model.sequence + 1;
    let identity = app.workspace_model.identity;
    let revision = app
        .workspace_model
        .views
        .iter()
        .find(|view| view.scope == scope)
        .unwrap()
        .revision;
    ModelUpdate::Changed {
        sequence,
        edit: ModelEdit::RetireEmptyChannel {
            home: crate::workspace_model::ChannelIncarnation {
                registry: identity,
                channel,
                creation_ordinal: 1,
            },
            expected_view_revision: revision,
        },
        changes: EdgeChanges {
            identity: Some(identity),
            effects: EditEffects {
                removed_channels: vec![channel],
                views: vec![ViewRevision {
                    scope: scope.clone(),
                    before: Some(revision),
                    after: None,
                }],
                ..Default::default()
            },
            views: ViewChanges {
                sequence,
                removed: vec![(scope, revision)],
                ..Default::default()
            },
        },
    }
}

/// How often the window said that the pane being typed in is gone.
fn told_of_loss(app: &Cagents) -> usize {
    app.notices
        .recent()
        .filter(|entry| {
            entry
                .notice
                .message
                .starts_with("The pane you were typing in is gone.")
        })
        .count()
}

/// Another window closes the only pane of the channel in front, and the
/// channel goes a moment later. What is typed in between and after was for the
/// lost pane, so it does nothing to the window nor to the pane of the channel
/// shown next, which has the keyboard once the typing pauses.
#[test]
fn typing_for_the_last_pane_of_a_channel_waits_for_the_next_channels() {
    use crate::app::tests::{KeyPress, Keyboard};
    use cosmic::iced::keyboard::{Modifiers, key::Named};

    let directory = tempfile::tempdir().unwrap();
    for chat in [true, false] {
        let (mut app, source, destination, lone, next) = alone(chat, directory.path());
        let mut window = Keyboard::new(&mut app);
        window.press(Named::Shift);
        let tab = window.app.card_header_widget_id(lone);
        window.focus(&tab);

        let closed = closed_edge(window.app, source, lone);
        let closed = window
            .app
            .update(Message::WorkspaceModelObserved(Box::new(closed)));
        window.run_operations(closed);
        assert_eq!(window.app.workspace.focused(), None, "chat: {chat}");
        assert!(window.app.waits_for_a_pane(), "chat: {chat}");
        assert_eq!(told_of_loss(window.app), 0, "nothing was typed yet");

        // A chat has no use for Ctrl+P, so there it is the window's.
        let chords: &[&str] = if chat { &["w"] } else { &["p", "w", "c"] };
        for chord in chords {
            window.press_key(KeyPress::character(chord).modifiers(Modifiers::CTRL));
            assert!(!window.app.palette.is_open(), "Ctrl+{chord}, chat: {chat}");
            assert!(window.app.waits_for_a_pane(), "Ctrl+{chord}, chat: {chat}");
        }
        // Tab would go to the window's first control, and Enter press it.
        for key in [Named::Tab, Named::Enter] {
            let (messages, heard) = window.deliver(key);
            assert!(
                matches!(heard, Message::KeyEvent { captured: true, .. }),
                "{key:?}, chat: {chat}"
            );
            for message in messages.into_iter().chain([heard]) {
                window.update(message);
            }
            assert_eq!(window.focused(), None, "{key:?}, chat: {chat}");
        }
        assert_eq!(told_of_loss(window.app), 1, "chat: {chat}");

        let retired = retired_edge(window.app, source);
        let retired = window
            .app
            .update(Message::WorkspaceModelObserved(Box::new(retired)));
        window.run_operations(retired);
        assert_eq!(window.app.durable.active_channel, Some(destination));
        assert_eq!(window.app.workspace.focused(), Some(next));
        assert!(window.app.landed_on(next), "chat: {chat}");
        let tab = window.app.card_header_widget_id(next);
        assert_eq!(window.focused(), Some(tab.clone()), "chat: {chat}");
        let draft = window.app.chat_composer_text(next);
        let (messages, heard) = window.deliver_letter("x");
        for message in messages.into_iter().chain([heard]) {
            window.update(message);
        }
        window.press(Named::Enter);
        assert_eq!(window.focused(), Some(tab), "chat: {chat}");
        assert_eq!(window.app.chat_composer_text(next), draft);
        assert_eq!(told_of_loss(window.app), 1, "it is said once");

        let paused = window.app.pause_typing();
        let handed_on = window.app.update(paused);
        window.run_operations(handed_on);
        assert!(!window.app.has_landing());
        assert_eq!(
            window.focused(),
            Some(window.app.card_keyboard_focus(next)),
            "chat: {chat}"
        );
    }
}

/// A press while no pane is in front ends the wait, as it does over a pane, so
/// the next channel's has the keyboard at once.
#[test]
fn a_press_ends_the_wait_for_a_pane_yet_to_come() {
    use crate::app::{keyboard_focus::LandingEvent, tests::Keyboard};

    let directory = tempfile::tempdir().unwrap();
    for chat in [true, false] {
        let (mut app, source, _, lone, next) = alone(chat, directory.path());
        let mut window = Keyboard::new(&mut app);
        window.press(cosmic::iced::keyboard::key::Named::Shift);
        let closed = closed_edge(window.app, source, lone);
        let closed = window
            .app
            .update(Message::WorkspaceModelObserved(Box::new(closed)));
        window.run_operations(closed);
        assert!(window.app.waits_for_a_pane(), "chat: {chat}");
        drop(window.app.update(Message::Landing(LandingEvent::Pressed)));
        assert!(!window.app.has_landing(), "chat: {chat}");
        let retired = retired_edge(window.app, source);
        let retired = window
            .app
            .update(Message::WorkspaceModelObserved(Box::new(retired)));
        window.run_operations(retired);
        assert_eq!(window.app.workspace.focused(), Some(next));
        assert!(!window.app.landed_on(next), "chat: {chat}");
        assert_eq!(
            window.focused(),
            Some(window.app.card_keyboard_focus(next)),
            "chat: {chat}"
        );
    }
}

/// A notification pressed while no pane is in front asks for the one it opens,
/// so that one isn't waited for.
#[test]
fn a_notification_ends_the_wait_for_a_pane_yet_to_come() {
    let directory = tempfile::tempdir().unwrap();
    let (mut app, source, _, lone, _) = alone(true, directory.path());
    let closed = closed_edge(&app, source, lone);
    drop(app.update(Message::WorkspaceModelObserved(Box::new(closed))));
    assert!(app.waits_for_a_pane());
    drop(
        app.update_notifications(crate::app::notification_ui::Action::Activated(
            crate::notifications::Target::Session(crate::model::TerminalId::new()),
        )),
    );
    assert!(!app.has_landing());
}

/// Typing in the sidebar goes on there when the only pane of the channel in
/// front goes: none of it was for the pane.
#[test]
fn the_last_pane_lost_while_the_sidebar_has_the_keyboard_starts_no_wait() {
    use crate::app::tests::Keyboard;

    let directory = tempfile::tempdir().unwrap();
    let (mut app, source, _, lone, _) = alone(false, directory.path());
    let mut window = Keyboard::new(&mut app);
    window.update(Message::FocusProjectSearch);
    let closed = closed_edge(window.app, source, lone);
    window.update(Message::WorkspaceModelObserved(Box::new(closed)));
    assert!(!window.app.waits_for_a_pane());
    assert_eq!(window.focused(), Some(crate::sidebar::search_focus_id()));
    let (messages, heard) = window.deliver_letter("x");
    for message in messages.into_iter().chain([heard]) {
        window.update(message);
    }
    assert_eq!(window.app.sidebar_state.query(), "x");
    assert_eq!(told_of_loss(window.app), 0);
}

/// Terminals closed here one after the other, each gone from the registry
/// before the daemon has answered its close. Whoever closes them asked for the
/// next one, so no close waits and nothing is said to be lost.
#[test]
fn terminals_closed_here_in_a_row_leave_no_wait() {
    use crate::app::tests::KeyPress;
    use cosmic::iced::keyboard::Modifiers;

    let directory = tempfile::tempdir().unwrap();
    let (mut app, source, _, [shown, _]) = two_panes(0);
    let panes = [(); 3].map(|()| terminal_like(&shown));
    replace_panes(&mut app.workspace_model.views[0], panes.to_vec());
    drop(app.reconcile_shared_views());
    attach_terminals(&mut app, &panes.each_ref(), directory.path());
    drop(app.focus_workspace_card(panes[0].id));
    drop(app.workspace.resize_viewport(1600.0));
    drop(app.update(Message::Landing(
        crate::app::keyboard_focus::LandingEvent::Pressed,
    )));
    assert_eq!(app.workspace.order().count(), 3);

    for left in [2, 1, 0] {
        let front = app.workspace.focused().expect("a terminal is in front");
        drop(
            app.update(
                KeyPress::character("w")
                    .modified("W")
                    .modifiers(Modifiers::CTRL | Modifiers::SHIFT)
                    .message(false),
            ),
        );
        assert!(app.pane_close_owned(front), "its close began, {left} left");
        assert!(app.workspace.order().any(|card| card == front));
        let closed = closed_edge(&app, source, front);
        drop(app.update(Message::WorkspaceModelObserved(Box::new(closed))));
        assert_eq!(app.workspace.order().count(), left);
        assert!(!app.has_landing(), "{left} left");
        assert_eq!(told_of_loss(&app), 0, "{left} left");
    }
}

/// An automation's terminal takes its record with it when it goes. What is
/// typed next was for its shell all the same.
#[test]
fn a_chord_typed_for_an_automations_lost_terminal_does_nothing_to_the_window() {
    use crate::app::tests::KeyPress;
    use cosmic::iced::keyboard::Modifiers;

    let directory = tempfile::tempdir().unwrap();
    let (mut app, _, _, front, next) = beside(true, directory.path());
    let terminal = terminal_like(&app.workspace_model.views[0].panes[0]);
    let gone = terminal.id;
    let view = &mut app.workspace_model.views[0];
    assert_eq!(view.panes[0].id, front);
    let neighbour = view.panes[1].clone();
    replace_panes(view, vec![terminal.clone(), neighbour]);
    drop(app.reconcile_shared_views());
    attach_terminals(&mut app, &[&terminal], directory.path());
    drop(app.focus_workspace_card(gone));
    drop(app.update(Message::Landing(
        crate::app::keyboard_focus::LandingEvent::Pressed,
    )));
    assert_eq!(app.workspace.focused(), Some(gone));

    let anchor = app.workspace.capture_viewport_anchor();
    app.detach_automation_pane(gone);
    assert!(app.card_state(gone).is_none());
    drop(app.finish_shared_viewport_projection(Some(gone), anchor));
    assert_eq!(app.workspace.focused(), Some(next));
    assert!(app.landed_on(next));
    drop(
        app.update(
            KeyPress::character("p")
                .modifiers(Modifiers::CTRL)
                .message(false),
        ),
    );
    assert!(!app.palette.is_open());
    assert!(app.landed_on(next));
    assert_eq!(told_of_loss(&app), 1);
}

/// This window moved a pane that wasn't in front. That says nothing about a
/// later loss of the pane that is.
#[test]
fn moving_a_pane_from_behind_another_hides_no_later_loss() {
    let directory = tempfile::tempdir().unwrap();
    let (mut app, source, _, front, next) = beside(true, directory.path());
    let operation = uuid::Uuid::new_v4();
    app.shared_views.requested_transfers.insert(
        operation,
        RequestedTransfer {
            card: next,
            created_channel: None,
        },
    );
    assert_eq!(app.workspace.focused(), Some(front));
    app.acknowledge_view_edit(Scope::Channel(source), Some(operation));
    drop(app.focus_workspace_card(next));
    let view = &mut app.workspace_model.views[0];
    view.revision += 1;
    view.apply(&Change::Remove { id: next }).unwrap();
    drop(app.reconcile_shared_views());
    assert_eq!(app.workspace.focused(), Some(front));
    assert!(app.landed_on(front));
}

/// The person opens a channel from the sidebar whose panes haven't been read.
/// The first to arrive has the keyboard, as if it had been there, unless they
/// have pressed something since.
#[test]
fn the_first_pane_of_a_channel_just_opened_has_the_keyboard() {
    use crate::app::tests::Keyboard;

    for pressed in [false, true] {
        let (mut app, _, destination, [pane, _]) = two_panes(0);
        drop(app.workspace.resize_viewport(1600.0));
        let mut window = Keyboard::new(&mut app);
        window.press(cosmic::iced::keyboard::key::Named::Shift);
        let opened = window.app.navigate_to_channel(destination);
        window.run_operations(opened);
        assert_eq!(window.app.workspace.focused(), None);
        window.update(Message::FocusProjectSearch);
        if pressed {
            window.press(cosmic::iced::keyboard::key::Named::Shift);
        }
        let mut arriving = pane;
        arriving.id = CardId::new();
        if let CardKind::Browser(browser) = &mut arriving.kind {
            browser.id = BrowserId::new();
        }
        let card = arriving.id;
        let view = &mut window.app.workspace_model.views[1];
        view.revision += 1;
        view.panes.push(arriving);
        let arrived = window.app.reconcile_shared_views();
        window.run_operations(arrived);
        assert_eq!(window.app.workspace.focused(), Some(card));
        let expected = if pressed {
            crate::sidebar::search_focus_id()
        } else {
            window.app.card_keyboard_focus(card)
        };
        assert_eq!(window.focused(), Some(expected), "pressed: {pressed}");
    }
}

/// A terminal and a browser in "Drafts", the terminal shown by this window
/// alone in a pane it named, with `focus` focused.
fn a_terminal_of_this_windows_own(focus: usize) -> (Cagents, ChannelId, ChannelId, [Pane; 2]) {
    let (mut app, source, destination, [mut own, stays]) = two_panes(1);
    own.kind = moving_terminal_kind();
    let CardKind::Terminal(session) = &own.kind else {
        unreachable!("a terminal");
    };
    let terminal = session.id;
    app.workspace_model.views[0].panes[0] = own.clone();
    app.workspace_model.views[0].revision += 1;
    drop(app.reconcile_shared_views());
    if app.terminal_start_in_flight(own.id) {
        drop(app.update(Message::TerminalStarted {
            intent: TerminalStartIntent::Background,
            card: own.id,
            terminal,
            result: Err("fixture terminal attach was intentionally not executed".into()),
        }));
    }
    app.workspace_model.views[0].panes.remove(0);
    app.workspace_model.views[0].revision += 1;
    app.retain_local_pane(own.id);
    app.chrome_ui
        .user_titles
        .insert(own.id, "Build watch".into());
    drop(app.reconcile_shared_views());
    assert!(holds(&app, source, own.id));
    let panes = [own, stays];
    drop(app.focus_workspace_card(panes[focus].id));
    assert_eq!(app.durable.active_channel, Some(source));
    assert_eq!(app.workspace.focused(), Some(panes[focus].id));
    (app, source, destination, panes)
}

/// The edge that gives `own`'s terminal a shared pane in `channel`, as moving
/// it from the command line does, and that pane.
fn insert_edge(app: &Cagents, own: &Pane, channel: ChannelId) -> (ModelUpdate, Pane) {
    let shared = Pane {
        id: CardId::new(),
        title: "repo".into(),
        user_title: None,
        ..own.clone()
    };
    let sequence = app.workspace_model.sequence + 1;
    let mut view = app
        .workspace_model
        .views
        .iter()
        .find(|view| view.scope == Scope::Channel(channel))
        .unwrap()
        .clone();
    let before = view.revision;
    view.revision += 1;
    view.panes.push(shared.clone());
    let edge = ModelUpdate::Changed {
        sequence,
        edit: ModelEdit::ChangeView {
            scope: view.scope.clone(),
            expected_revision: before,
            operation: uuid::Uuid::new_v4(),
            change: Change::Insert {
                pane: shared.clone(),
                before: None,
            },
        },
        changes: EdgeChanges {
            identity: Some(app.workspace_model.identity),
            effects: EditEffects {
                views: vec![ViewRevision {
                    scope: view.scope.clone(),
                    before: Some(before),
                    after: Some(view.revision),
                }],
                ..Default::default()
            },
            views: ViewChanges {
                sequence,
                views: vec![view],
                ..Default::default()
            },
        },
    };
    (edge, shared)
}

/// A terminal started from the command line is a pane of each window's own.
/// Moved from the command line, it becomes one shared pane, which this window
/// follows and which keeps the name the person gave it (#5705).
#[test]
fn a_window_follows_its_own_pane_into_the_shared_one_that_takes_its_place() {
    let (mut app, source, destination, [own, _]) = a_terminal_of_this_windows_own(0);
    let (tx, rx) = test_model_channel();
    app.workspace_model_tx = tx;
    let (edge, shared) = insert_edge(&app, &own, destination);
    drop(app.update(Message::WorkspaceModelObserved(Box::new(edge))));

    assert!(holds(&app, destination, shared.id));
    assert!(!holds(&app, source, own.id));
    assert_eq!(app.durable.active_channel, Some(destination));
    assert_eq!(app.workspace.focused(), Some(shared.id));
    assert_eq!(notice(&app), Some("Moved to Release notes"));
    assert_eq!(
        app.chrome_ui
            .user_titles
            .get(&shared.id)
            .map(String::as_str),
        Some("Build watch")
    );
    let named = std::iter::from_fn(|| rx.try_recv().ok()).any(|edit| {
        matches!(
            edit,
            ModelEdit::ChangeView { change: Change::Update { pane, .. }, .. }
                if pane.id == shared.id && pane.user_title.as_deref() == Some("Build watch")
        )
    });
    assert!(named, "the other windows hear the name too");
}

#[test]
fn a_window_reading_another_pane_hears_where_its_own_went() {
    let (mut app, source, destination, [own, stays]) = a_terminal_of_this_windows_own(1);
    let (edge, shared) = insert_edge(&app, &own, destination);
    drop(app.update(Message::WorkspaceModelObserved(Box::new(edge))));

    assert!(holds(&app, destination, shared.id));
    assert_eq!(app.durable.active_channel, Some(source));
    assert_eq!(app.workspace.focused(), Some(stays.id));
    assert_eq!(notice(&app), Some("Build watch moved to Release notes"));
}

/// In the workspace view the slot goes on showing the terminal, focused.
#[test]
fn a_slot_keeps_a_pane_that_became_shared() {
    for moves in [true, false] {
        slot_keeps_shared_pane(moves);
    }
}

fn slot_keeps_shared_pane(moves: bool) {
    let (mut app, source, destination, [own, stays]) = a_terminal_of_this_windows_own(0);
    let destination = if moves { destination } else { source };
    app.settings
        .set_experiment(crate::settings::Experiment::WorkspaceView, true);
    app.slots_ui.ready = true;
    drop(app.update(Message::Slots(crate::app::slots::Action::Toggle)));
    assert!(app.slots_shown());
    let shown = |app: &Cagents| app.workspace.order().collect::<HashSet<_>>();
    assert_eq!(shown(&app), HashSet::from([own.id, stays.id]));

    let (edge, shared) = insert_edge(&app, &own, destination);
    drop(app.update(Message::WorkspaceModelObserved(Box::new(edge))));

    assert!(app.slots_shown());
    assert_eq!(shown(&app), HashSet::from([shared.id, stays.id]));
    assert_eq!(app.workspace.focused(), Some(shared.id));
    if !moves {
        assert_eq!(notice(&app), None);
    }
}

/// Shared in the channel it is already in, nothing moved: the keyboard stays
/// with it.
#[test]
fn a_pane_shared_where_it_is_keeps_the_keyboard() {
    let (mut app, source, _, [own, _]) = a_terminal_of_this_windows_own(0);
    let (edge, shared) = insert_edge(&app, &own, source);
    drop(app.update(Message::WorkspaceModelObserved(Box::new(edge))));

    assert!(holds(&app, source, shared.id));
    assert!(!holds(&app, source, own.id));
    assert_eq!(app.workspace.focused(), Some(shared.id));
    assert_eq!(notice(&app), None);
}

#[test]
fn a_window_reading_another_pane_stays_and_offers_the_moved_one() {
    let (mut app, source, destination, [moved, stays]) = two_panes(1);
    let edge = transfer_edge(&app, moved.id, source, destination, uuid::Uuid::new_v4());
    drop(app.update(Message::WorkspaceModelObserved(Box::new(edge))));

    assert!(holds(&app, destination, moved.id));
    assert_eq!(app.durable.active_channel, Some(source));
    assert_eq!(app.workspace.focused(), Some(stays.id));
    // The pane by its own name, not by the channel it now leads.
    assert_eq!(notice(&app), Some("example.com moved to Release notes"));

    drop(app.update(Message::MovedPane(pane_follow::Action::Open)));
    assert_eq!(app.durable.active_channel, Some(destination));
    assert_eq!(app.workspace.focused(), Some(moved.id));
    assert_eq!(notice(&app), None);
}

#[test]
fn the_notice_belongs_to_the_channel_it_describes() {
    let (mut app, source, destination, [moved, _]) = two_panes(1);
    let edge = transfer_edge(&app, moved.id, source, destination, uuid::Uuid::new_v4());
    drop(app.update(Message::WorkspaceModelObserved(Box::new(edge))));
    assert!(notice(&app).is_some());

    // Going to the pane some other way leaves nothing for the notice to do,
    // and coming back doesn't bring it back.
    let open = |channel_id| Message::Sidebar(SidebarAction::OpenChannel { channel_id });
    drop(app.update(open(destination)));
    assert_eq!(app.durable.active_channel, Some(destination));
    assert_eq!(notice(&app), None);
    drop(app.update(open(source)));
    assert_eq!(app.durable.active_channel, Some(source));
    assert_eq!(notice(&app), None);
}

#[test]
fn the_notice_goes_once_the_pane_it_offers_moves_on() {
    let (mut app, source, destination, [moved, _]) = two_panes(1);
    let edge = transfer_edge(&app, moved.id, source, destination, uuid::Uuid::new_v4());
    drop(app.update(Message::WorkspaceModelObserved(Box::new(edge))));
    assert!(notice(&app).is_some());

    // Moved back here, the pane is in sight and Open has nowhere to go.
    let edge = transfer_edge(&app, moved.id, destination, source, uuid::Uuid::new_v4());
    drop(app.update(Message::WorkspaceModelObserved(Box::new(edge))));
    assert!(holds(&app, source, moved.id));
    assert_eq!(app.durable.active_channel, Some(source));
    assert_eq!(notice(&app), None);
}

#[test]
fn the_notice_counts_down_once_someone_is_at_the_window() {
    let (mut app, source, destination, [moved, _]) = two_panes(0);
    let main = cosmic::iced::window::Id::RESERVED;
    app.core.set_main_window_id(Some(main));
    drop(
        app.update(Message::RefreshUi(crate::app::refresh_ui::Action::Focused(
            main, false,
        ))),
    );
    let edge = transfer_edge(&app, moved.id, source, destination, uuid::Uuid::new_v4());
    drop(app.update(Message::WorkspaceModelObserved(Box::new(edge))));
    assert_eq!(app.notices.next_expiry(), None, "nobody could read it yet");

    drop(
        app.update(Message::RefreshUi(crate::app::refresh_ui::Action::Focused(
            main, true,
        ))),
    );
    let left = app.notices.next_expiry().unwrap() - std::time::Instant::now();
    assert!(left > crate::app::NOTICE_SUCCESS_LIFETIME, "{left:?}");
}

/// Asks the registry to move `card`, and gives back the operation it asks
/// with.
fn ask_to_move(app: &mut Cagents, card: CardId, destination: ChannelId) -> uuid::Uuid {
    let (tx, rx) = test_model_channel();
    app.workspace_model_tx = tx;
    drop(app.move_pane_to_channel(card, destination));
    let ModelEdit::ChangeView { operation, .. } = rx.try_recv().unwrap() else {
        panic!("a transfer request");
    };
    operation
}

/// The person sent the pane away, so the window stays where they are and says
/// where the pane went, whichever of the registry's two answers comes first.
#[test]
fn a_window_does_not_chase_its_own_move_but_says_where_the_pane_went() {
    for receipt_first in [false, true] {
        let (mut app, source, destination, [moved, _]) = two_panes(0);
        let operation = ask_to_move(&mut app, moved.id, destination);
        assert_eq!(notice(&app), None, "nothing has moved yet");
        let edge = transfer_edge(&app, moved.id, source, destination, operation);
        let ModelUpdate::Changed {
            sequence,
            edit,
            changes,
        } = &edge
        else {
            unreachable!()
        };
        let receipt = ModelUpdate::Committed {
            receipt: crate::workspace_model::delta::EditReceipt {
                identity: app.workspace_model.identity,
                sequence: *sequence,
                effects: changes.effects.clone(),
            },
            edit: edit.clone(),
            views: changes.views.clone(),
        };
        let mut answers = [edge, receipt];
        if receipt_first {
            answers.reverse();
        }
        for (index, answer) in answers.into_iter().enumerate() {
            drop(app.update(Message::WorkspaceModelObserved(Box::new(answer))));
            assert!(holds(&app, destination, moved.id));
            assert_eq!(app.durable.active_channel, Some(source));
            assert_eq!(
                notice(&app),
                Some("example.com moved to Release notes"),
                "receipt first: {receipt_first}, answer {index}"
            );
        }

        drop(app.update(Message::MovedPane(pane_follow::Action::Open)));
        assert_eq!(app.durable.active_channel, Some(destination));
        assert_eq!(app.workspace.focused(), Some(moved.id));
    }
}

/// Moving a channel's last pane retires the channel, and the window goes on to
/// another one by itself. That is when the person most needs to know where the
/// pane went.
#[test]
fn the_notice_outlives_the_channel_the_move_emptied() {
    let (mut app, source, destination, [moved, _]) = two_panes(1);
    let edge = transfer_edge(&app, moved.id, source, destination, uuid::Uuid::new_v4());
    drop(app.update(Message::WorkspaceModelObserved(Box::new(edge))));
    let next = ChannelId::new();
    let durable = Arc::make_mut(&mut app.durable);
    let retired = durable
        .channels
        .iter_mut()
        .find(|channel| channel.id == source)
        .unwrap();
    retired.id = next;
    durable.active_channel = Some(next);
    app.retire_pane_follow_notice();
    assert_eq!(notice(&app), Some("example.com moved to Release notes"));

    // From there it goes as it would have: when the person goes elsewhere.
    Arc::make_mut(&mut app.durable).active_channel = Some(destination);
    app.retire_pane_follow_notice();
    assert_eq!(notice(&app), None);
}

#[test]
fn a_window_on_another_channel_is_left_alone() {
    let (mut app, source, destination, [moved, _]) = two_panes(0);
    drop(app.navigate_to_channel(destination));
    let edge = transfer_edge(&app, moved.id, source, destination, uuid::Uuid::new_v4());
    drop(app.update(Message::WorkspaceModelObserved(Box::new(edge))));

    assert!(holds(&app, destination, moved.id));
    assert_eq!(app.durable.active_channel, Some(destination));
    assert_eq!(notice(&app), None);
}

/// A peer brings a pane into the channel this window shows and then moves it
/// on, and both edges arrive together. The second edge's departure is read
/// against the window as the first left it, so the moved pane is offered
/// as it is when the edges arrive one at a time.
#[test]
fn a_run_offers_a_pane_an_earlier_edge_in_it_brought_here() {
    let outcome = |run: bool| {
        let (mut app, source, destination, [_, stays]) = two_panes(1);
        let mut arrived = stays.clone();
        arrived.id = CardId::new();
        arrived.title = "arrived".into();
        if let CardKind::Browser(browser) = &mut arrived.kind {
            browser.id = BrowserId::new();
        }
        let identity = app.workspace_model.identity;
        let sequence = app.workspace_model.sequence;
        let scope = Scope::Channel(source);
        let mut views = app.workspace_model.views.clone();
        let held = views.iter_mut().find(|view| view.scope == scope).unwrap();
        let before = held.revision;
        held.panes.push(arrived.clone());
        held.revision += 1;
        let inserted = held.clone();
        let insert = ModelUpdate::Changed {
            sequence: sequence + 1,
            edit: ModelEdit::ChangeView {
                scope: scope.clone(),
                expected_revision: before,
                operation: uuid::Uuid::new_v4(),
                change: Change::Insert {
                    pane: arrived.clone(),
                    before: None,
                },
            },
            changes: EdgeChanges {
                identity: Some(identity),
                effects: EditEffects {
                    views: vec![ViewRevision {
                        scope,
                        before: Some(before),
                        after: Some(before + 1),
                    }],
                    ..Default::default()
                },
                views: ViewChanges {
                    sequence: sequence + 1,
                    views: vec![inserted],
                    ..Default::default()
                },
            },
        };
        let (transfer, _) = transfer_over(
            identity,
            sequence + 2,
            views,
            arrived.id,
            source,
            destination,
            uuid::Uuid::new_v4(),
        );
        deliver(&mut app, vec![insert, transfer], run);
        (
            holds(&app, destination, arrived.id),
            app.durable.active_channel == Some(source),
            app.workspace.focused() == Some(stays.id),
            notice(&app).map(str::to_owned),
        )
    };
    let each = outcome(false);
    assert!(each.0, "the pane ends where the move put it");
    assert!(each.3.is_some(), "one at a time, the moved pane is offered");
    assert_eq!(outcome(true), each);
}

/// This window closed its last pane in a channel, and before the receipt
/// arrives a peer's pane came and went: the peer's move out and this
/// window's receipt arrive together. The channel is as empty as it is when
/// they arrive one at a time, so it retires the same way.
#[test]
fn a_run_retires_a_channel_its_edges_emptied() {
    let outcome = |run: bool| {
        let (mut app, source, destination, [moved, stays]) = two_panes(0);
        drop(app.navigate_to_channel(destination));
        // `stays` is this window's own pane, closed here: its removal is
        // published and closing it captured the channel for retirement.
        // `moved` is the peer's, adopted after that capture.
        app.card_state_mut(stays.id).unwrap().existence =
            crate::app::project_ui::removed_existence("closed");
        app.shared_views.closed.insert(stays.id);
        Arc::make_mut(&mut app.durable)
            .channels
            .iter_mut()
            .find(|channel| channel.id == source)
            .unwrap()
            .cards
            .retain(|&card| card != stays.id);
        let home = crate::workspace_model::ChannelIncarnation {
            registry: app.workspace_model.identity,
            channel: source,
            creation_ordinal: 1,
        };
        app.channel_ui
            .retire_candidates
            .insert(home, crate::app::channel_ui::Retirement::Closed);
        let (tx, rx) = test_model_channel();
        app.workspace_model_tx = tx;
        let identity = app.workspace_model.identity;
        let sequence = app.workspace_model.sequence;
        let (transfer, mut views) = transfer_over(
            identity,
            sequence + 1,
            app.workspace_model.views.clone(),
            moved.id,
            source,
            destination,
            uuid::Uuid::new_v4(),
        );
        let scope = Scope::Channel(source);
        let held = views.iter_mut().find(|view| view.scope == scope).unwrap();
        let before = held.revision;
        held.panes.clear();
        held.revision += 1;
        let emptied = held.clone();
        let receipt = ModelUpdate::Committed {
            receipt: crate::workspace_model::delta::EditReceipt {
                identity,
                sequence: sequence + 2,
                effects: EditEffects {
                    views: vec![ViewRevision {
                        scope: scope.clone(),
                        before: Some(before),
                        after: Some(before + 1),
                    }],
                    ..Default::default()
                },
            },
            edit: ModelEdit::ChangeView {
                scope,
                expected_revision: before,
                operation: uuid::Uuid::new_v4(),
                change: Change::Remove { id: stays.id },
            },
            views: ViewChanges {
                sequence: sequence + 2,
                views: vec![emptied],
                ..Default::default()
            },
        };
        deliver(&mut app, vec![transfer, receipt], run);
        std::iter::from_fn(|| rx.try_recv().ok())
            .filter(|edit| matches!(edit, ModelEdit::RetireEmptyChannel { .. }))
            .count()
    };
    assert_eq!(
        outcome(false),
        1,
        "one at a time, the emptied channel retires"
    );
    assert_eq!(outcome(true), 1);
}

/// A peer moves a pane out of a channel and then deletes the channel, and
/// both edges arrive together. Deleting retires the channel's own cards
/// only, so the moved pane stays open where it went, as it does when the
/// edges arrive one at a time.
#[test]
fn a_run_deleting_a_channel_keeps_the_pane_moved_out_of_it() {
    let outcome = |run: bool| {
        let (mut app, source, destination, [moved, _]) = two_panes(0);
        drop(app.navigate_to_channel(destination));
        let identity = app.workspace_model.identity;
        let sequence = app.workspace_model.sequence;
        let (transfer, views) = transfer_over(
            identity,
            sequence + 1,
            app.workspace_model.views.clone(),
            moved.id,
            source,
            destination,
            uuid::Uuid::new_v4(),
        );
        let scope = Scope::Channel(source);
        let revision = views
            .iter()
            .find(|view| view.scope == scope)
            .unwrap()
            .revision;
        let deleted = ModelUpdate::Changed {
            sequence: sequence + 2,
            edit: ModelEdit::DeleteChannel { id: source },
            changes: EdgeChanges {
                identity: Some(identity),
                effects: EditEffects {
                    removed_channels: vec![source],
                    views: vec![ViewRevision {
                        scope: scope.clone(),
                        before: Some(revision),
                        after: None,
                    }],
                    ..Default::default()
                },
                views: ViewChanges {
                    sequence: sequence + 2,
                    removed: vec![(scope, revision)],
                    ..Default::default()
                },
            },
        };
        deliver(&mut app, vec![transfer, deleted], run);
        // Torn down and adopted again would also end open where it went, so
        // the deletion must not have counted it among the channel's cards.
        (
            app.channel_ui.deleted_cards.contains(&moved.id),
            app.card_state(moved.id)
                .is_some_and(|state| state.existence.is_open()),
            holds(&app, destination, moved.id),
        )
    };
    assert_eq!(
        outcome(false),
        (false, true, true),
        "one at a time, the moved pane stays open where it went"
    );
    assert_eq!(outcome(true), (false, true, true));
}

/// An older edge on `channel` whose view the observer had to read, and read
/// at `read`: the channel as it stands in `views`, without the others.
fn channel_read_ahead(app: &Cagents, views: &[View], channel: ChannelId, read: u64) -> ModelUpdate {
    let scope = Scope::Channel(channel);
    let view = views.iter().find(|view| view.scope == scope).unwrap();
    ModelUpdate::Changed {
        sequence: read - 1,
        edit: ModelEdit::AgentsChanged,
        changes: EdgeChanges {
            identity: Some(app.workspace_model.identity),
            views: ViewChanges {
                sequence: read - 1,
                observed: HashMap::from([(scope, read)]),
                views: vec![view.clone()],
                ..Default::default()
            },
            ..Default::default()
        },
    }
}

fn is_open(app: &Cagents, card: CardId) -> bool {
    app.cards.contains_key(&card)
        && app
            .card_state(card)
            .is_some_and(|state| state.existence.is_open())
}

fn said(app: &Cagents) -> Vec<String> {
    app.status
        .iter()
        .chain(app.notices.recent().map(|entry| &entry.notice))
        .map(|notice| notice.message.to_string())
        .collect()
}

/// A channel read on its own can show a move half done: the pane gone from
/// the channel it left, or in the one it went to and still in the other. The
/// window keeps the one pane it has through both, says nothing about it
/// closing and publishes no move of its own.
#[test]
fn a_moved_pane_stays_open_whichever_of_its_channels_is_read_first() {
    for source_first in [true, false] {
        let (mut app, source, destination, [moved, _]) = two_panes(1);
        let (tx, rx) = test_model_channel();
        app.workspace_model_tx = tx;
        let before = said(&app);
        let sequence = app.workspace_model.sequence + 2;
        let (edge, views) = transfer_over(
            app.workspace_model.identity,
            sequence,
            app.workspace_model.views.clone(),
            moved.id,
            source,
            destination,
            uuid::Uuid::new_v4(),
        );
        let first = if source_first { source } else { destination };
        let read = channel_read_ahead(&app, &views, first, sequence);
        deliver(&mut app, vec![read], false);
        assert!(is_open(&app, moved.id), "source first: {source_first}");
        assert_eq!(holds(&app, source, moved.id), source_first);
        assert_eq!(holds(&app, destination, moved.id), !source_first);
        assert_eq!(said(&app), before, "source first: {source_first}");

        deliver(&mut app, vec![edge], false);
        assert!(is_open(&app, moved.id), "source first: {source_first}");
        assert!(!holds(&app, source, moved.id));
        assert!(holds(&app, destination, moved.id));
        assert!(!app.shared_views.retained.contains(&moved.id));
        assert_eq!(
            notice(&app),
            source_first.then_some("example.com moved to Release notes")
        );
        let published = std::iter::from_fn(|| rx.try_recv().ok())
            .filter(|edit| matches!(edit, ModelEdit::ChangeView { .. }))
            .collect::<Vec<_>>();
        assert_eq!(published, [], "source first: {source_first}");
    }
}

/// The pane being read is in the channel it went to before the edit that moved
/// it arrives. The window goes with it all the same, and what is typed goes on
/// there, unless the person has turned to the pane beside it by then.
#[test]
fn a_window_follows_a_pane_read_where_it_went_ahead_of_its_move() {
    use crate::app::{keyboard_focus::LandingEvent, tests::Keyboard};

    for (run, turned) in [(false, false), (true, false), (false, true)] {
        let (mut app, source, destination, [moved, stays]) = two_panes(0);
        let sequence = app.workspace_model.sequence + 2;
        let (edge, views) = transfer_over(
            app.workspace_model.identity,
            sequence,
            app.workspace_model.views.clone(),
            moved.id,
            source,
            destination,
            uuid::Uuid::new_v4(),
        );
        let read = channel_read_ahead(&app, &views, destination, sequence);
        if run {
            deliver(&mut app, vec![read, edge], true);
        } else {
            deliver(&mut app, vec![read], false);
            assert!(!holds(&app, source, moved.id));
            assert_eq!(app.workspace.focused(), Some(stays.id));
            if turned {
                drop(app.update(Message::Landing(LandingEvent::Pressed)));
                Keyboard::new(&mut app).press(cosmic::iced::keyboard::key::Named::Shift);
            }
            deliver(&mut app, vec![edge], false);
        }
        let (channel, front, said) = if turned {
            (source, stays.id, "example.com moved to Release notes")
        } else {
            (destination, moved.id, "Moved to Release notes")
        };
        let case = format!("one run: {run}, turned to the other: {turned}");
        assert_eq!(app.durable.active_channel, Some(channel), "{case}");
        assert_eq!(app.workspace.focused(), Some(front), "{case}");
        assert_eq!(notice(&app), Some(said), "{case}");
        assert!(!app.has_landing(), "{case}");
    }
}

/// A close another window made looks the same in a channel read on its own,
/// so the pane closes here once the edit that closed it says so.
#[test]
fn a_close_read_ahead_of_its_edit_closes_the_pane_when_the_edit_arrives() {
    let (mut app, source, _, [closed, stays]) = two_panes(1);
    let before = said(&app);
    let sequence = app.workspace_model.sequence + 2;
    let mut views = app.workspace_model.views.clone();
    let scope = Scope::Channel(source);
    let view = views.iter_mut().find(|view| view.scope == scope).unwrap();
    let revision = view.revision;
    let change = Change::Remove { id: closed.id };
    assert!(view.apply(&change).unwrap());
    view.revision += 1;
    let emptied = view.clone();
    let read = channel_read_ahead(&app, &views, source, sequence);
    deliver(&mut app, vec![read], false);
    assert!(is_open(&app, closed.id), "nothing says it closed yet");
    assert!(holds(&app, source, closed.id));
    assert_eq!(said(&app), before);

    let edge = ModelUpdate::Changed {
        sequence,
        edit: ModelEdit::ChangeView {
            scope: scope.clone(),
            expected_revision: revision,
            operation: uuid::Uuid::new_v4(),
            change,
        },
        changes: EdgeChanges {
            identity: Some(app.workspace_model.identity),
            effects: EditEffects {
                views: vec![ViewRevision {
                    scope,
                    before: Some(revision),
                    after: Some(revision + 1),
                }],
                closed: vec![closed.id],
                ..Default::default()
            },
            views: ViewChanges {
                sequence,
                views: vec![emptied],
                ..Default::default()
            },
        },
    };
    deliver(&mut app, vec![edge], false);
    assert!(!app.card_state(closed.id).unwrap().existence.is_open());
    assert!(!holds(&app, source, closed.id));
    assert!(is_open(&app, stays.id));
}

/// The window stops after reading only the channel a pane left. Started
/// again, it offers its views to the registry, which closes in every window
/// what they name closed: never the pane that only moved.
#[test]
fn a_restart_after_half_a_move_closes_the_pane_nowhere() {
    let (mut app, source, destination, [moved, _]) = two_panes(1);
    let sequence = app.workspace_model.sequence + 2;
    let (_, views) = transfer_over(
        app.workspace_model.identity,
        sequence,
        app.workspace_model.views.clone(),
        moved.id,
        source,
        destination,
        uuid::Uuid::new_v4(),
    );
    let read = channel_read_ahead(&app, &views, source, sequence);
    deliver(&mut app, vec![read], false);
    app.workspace_model.views = views;
    assert_eq!(
        super::removal_tests::seeded_closes_after_a_restart(&mut app),
        []
    );
}

/// A window can hold the tombstone of a pane it once took for closed because
/// a view had stopped listing it. A registry that lists the pane knows better,
/// so only a close someone made goes out with the seed.
#[test]
fn a_seed_names_only_panes_someone_closed() {
    for (reason, asked) in [
        ("pane closed in another client", false),
        ("empty channel removed by cagents", false),
        ("channel no longer exists", false),
        ("closed by user", true),
    ] {
        let (mut app, _, _, [closed, _]) = two_panes(1);
        app.card_state_mut(closed.id).unwrap().existence =
            crate::app::project_ui::removed_existence(reason);
        let expected = if asked { vec![closed.id] } else { vec![] };
        assert_eq!(
            super::removal_tests::seeded_closes_after_a_restart(&mut app),
            expected,
            "{reason}"
        );
    }
}

/// Someone moved a channel's panes to another and the channel went away, all
/// while this window was disconnected, so one complete model tells it. The
/// panes are where they were put: the window publishes no move out of the
/// channel that is gone, which the registry would refuse, and none within the
/// channel they are in, which would reorder it in every window.
#[test]
fn a_reconnect_after_a_channel_lost_its_panes_and_went_publishes_no_move() {
    let (mut app, source, destination, [first, second]) = two_panes(0);
    let (tx, rx) = test_model_channel();
    app.workspace_model_tx = tx;
    app.persist();
    assert!(
        app.shared_views
            .baseline
            .get(&Scope::Channel(source))
            .is_some_and(|panes| panes.len() == 2)
    );
    let mut model = app.workspace_model.clone();
    for pane in [first.id, second.id] {
        views::transfer(
            &mut model.views,
            &Scope::Channel(source),
            pane,
            &Scope::Channel(destination),
            None,
        )
        .unwrap();
    }
    model.sequence += 3;
    model.channels.retain(|channel| channel.id != source);
    model
        .views
        .retain(|view| view.scope != Scope::Channel(source));
    for view in &mut model.views {
        view.revision += 2;
    }
    std::iter::from_fn(|| rx.try_recv().ok()).for_each(drop);
    deliver(&mut app, vec![ModelUpdate::Read(model)], false);
    app.persist();

    assert!(app.durable.channels.iter().all(|row| row.id != source));
    for pane in [first.id, second.id] {
        assert!(is_open(&app, pane));
        assert!(holds(&app, destination, pane));
    }
    // Which of two baselines naming one pane is taken for its home is down to
    // the map's order, so what published is not enough to go by.
    assert!(
        !app.shared_views
            .baseline
            .contains_key(&Scope::Channel(source))
    );
    let published = std::iter::from_fn(|| rx.try_recv().ok())
        .filter(|edit| matches!(edit, ModelEdit::ChangeView { .. }))
        .collect::<Vec<_>>();
    assert_eq!(published, []);
    assert!(app.shared_views.pending.is_empty());
}

/// Whether this window's deletion of `channel` is done.
fn deleted_here(app: &Cagents, channel: ChannelId) -> bool {
    !app.channel_ui.is_deleting(channel)
        && app.channel_ui.was_deleted(channel)
        && app.durable.channels.iter().all(|row| row.id != channel)
}

/// This window deletes a channel just after someone moved a pane out of it,
/// and the registry's receipt arrives ahead of the edit that moved the pane.
/// The pane is in neither channel then, and must not close for it.
#[test]
fn a_deletion_answered_ahead_of_a_move_keeps_the_moved_pane() {
    for run in [false, true] {
        let (mut app, source, destination, [moved, stays]) = two_panes(1);
        let (tx, rx) = test_model_channel();
        app.workspace_model_tx = tx;
        let mut registry = app.workspace_model.clone();
        registry.sequence += 1;
        let (transfer, views) = transfer_over(
            registry.identity,
            registry.sequence,
            registry.views.clone(),
            moved.id,
            source,
            destination,
            uuid::Uuid::new_v4(),
        );
        registry.views = views;
        drop(app.delete_channel(source));
        let answer = test_server::channel_deleted(&registry, source);
        let ModelUpdate::Committed {
            receipt,
            edit,
            views,
        } = answer.clone()
        else {
            unreachable!()
        };
        let echo = ModelUpdate::Changed {
            sequence: receipt.sequence,
            edit,
            changes: EdgeChanges {
                identity: Some(receipt.identity),
                views,
                effects: receipt.effects,
            },
        };

        deliver(&mut app, vec![answer], false);
        assert!(is_open(&app, moved.id), "in a run: {run}");
        assert!(app.channel_ui.is_deleting(source));

        deliver(&mut app, vec![transfer, echo], run);
        assert!(deleted_here(&app, source), "in a run: {run}");
        assert!(is_open(&app, moved.id), "in a run: {run}");
        assert!(holds(&app, destination, moved.id));
        assert!(!app.channel_ui.deleted_cards.contains(&moved.id));
        assert!(!is_open(&app, stays.id));
        // The channel the window went to may have opened a pane of its own.
        let published = std::iter::from_fn(|| rx.try_recv().ok())
            .filter(|edit| {
                matches!(edit, ModelEdit::ChangeView { change, .. }
                    if change.pane_id() == moved.id)
            })
            .collect::<Vec<_>>();
        assert_eq!(published, [], "in a run: {run}");
    }
}

/// The registry that deleted the channel is replaced before the window
/// handles its receipt, the only answer it will get. The deletion is done,
/// unless the new registry lists the channel, which is then asked as well,
/// once it takes changes.
#[test]
fn a_deletion_a_replaced_registry_answered_is_settled() {
    for (listed, held) in [(false, false), (true, false), (true, true)] {
        let (mut app, source, _, [first, second]) = two_panes(0);
        let (tx, rx) = test_model_channel();
        app.workspace_model_tx = tx;
        let asked = || {
            std::iter::from_fn(|| rx.try_recv().ok())
                .filter(|edit| matches!(edit, ModelEdit::DeleteChannel { id } if *id == source))
                .count()
        };
        drop(app.delete_channel(source));
        assert_eq!(asked(), 1);
        let answer = test_server::channel_deleted(&app.workspace_model, source);
        let mut replacement = app.workspace_model.clone();
        replacement.identity = uuid::Uuid::new_v4();
        if !listed {
            replacement.channels.retain(|row| row.id != source);
            replacement
                .views
                .retain(|view| view.scope != Scope::Channel(source));
        }
        deliver(&mut app, vec![test_server::connected(replacement)], false);
        assert!(app.channel_ui.is_deleting(source), "listed: {listed}");
        assert_eq!(asked(), 0);
        if held {
            drop(observe_reopening(&mut app));
        }

        deliver(&mut app, vec![answer], false);
        if held {
            assert!(app.channel_ui.is_deleting(source));
            assert!(is_open(&app, first.id) && is_open(&app, second.id));
            assert_eq!(asked(), 0, "a registry still starting takes no changes");
            let ready = test_server::connected(app.workspace_model.clone());
            deliver(&mut app, vec![ready], false);
        }
        if listed {
            assert!(app.channel_ui.is_deleting(source));
            assert!(is_open(&app, first.id) && is_open(&app, second.id));
            assert_eq!(asked(), 1, "the new registry is asked");
            let answer = test_server::channel_deleted(&app.workspace_model, source);
            deliver(&mut app, vec![answer], false);
        }
        assert!(deleted_here(&app, source), "listed: {listed}");
        assert!(!is_open(&app, first.id) && !is_open(&app, second.id));
        assert_eq!(asked(), 0, "listed: {listed}");
    }
}

/// The connection drops while the registry is still to answer a deletion,
/// which it either made or never received. The publisher sends the deletion
/// again on the next connection, and that answer finishes it.
#[test]
fn a_deletion_waiting_through_a_lost_connection_is_settled() {
    for received in [false, true] {
        let (mut app, source, _, [first, second]) = two_panes(0);
        let (tx, _rx) = test_model_channel();
        app.workspace_model_tx = tx;
        Arc::make_mut(&mut app.durable).workspace_model_identity =
            Some(app.workspace_model.identity);
        drop(app.delete_channel(source));
        let mut registry = app.workspace_model.clone();
        registry.sequence += 1;
        if received {
            registry.channels.retain(|row| row.id != source);
            registry
                .views
                .retain(|view| view.scope != Scope::Channel(source));
        }
        let mut answer = test_server::channel_deleted(&registry, source);
        if received && let ModelUpdate::Committed { receipt, views, .. } = &mut answer {
            // Deleting it again changes nothing.
            receipt.sequence = registry.sequence;
            views.sequence = registry.sequence;
        }
        deliver(&mut app, vec![test_server::connected(registry)], false);
        assert!(app.channel_ui.is_deleting(source), "received: {received}");

        deliver(&mut app, vec![answer], false);
        assert!(deleted_here(&app, source), "received: {received}");
        assert!(!is_open(&app, first.id) && !is_open(&app, second.id));
    }
}
