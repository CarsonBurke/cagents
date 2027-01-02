use super::*;
use crate::agent::{Activity, ActivityState, Provider};
use crate::app::chat_ui::tests::{live_chat_in, write};
use crate::app::tests::context_inspector_test_app;
use crate::workspace_model::ModelProject;

struct Fixture {
    app: Cagents,
    _directory: tempfile::TempDir,
    channel: ChannelId,
    first: CardId,
    second: CardId,
}

/// A window on the channel "Investigation", which holds an open file left of
/// two idle chats, the first of them in front.
fn fixture() -> Fixture {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().to_path_buf();
    let mut app = context_inspector_test_app(false);
    let first = live_chat_in(&mut app, Provider::Claude, &path, Some("first"));
    let second = live_chat_in(&mut app, Provider::Claude, &path, Some("second"));
    let project = ProjectId::new();
    let channel = ChannelId::new();
    let file = CardId::new();
    let durable = Arc::make_mut(&mut app.durable);
    let mut pane = durable.cards[0].clone();
    pane.id = file;
    pane.title = "notes.txt".into();
    pane.kind = CardKind::Repository(crate::model::RepositoryView {
        project,
        repository: path.clone(),
        worktree: path.clone(),
        selected_file: None,
        reveal: None,
    });
    durable.cards.insert(0, pane);
    for (card, width) in durable.cards.iter_mut().zip([0.3, 0.4, 0.6]) {
        card.width_fraction = width;
    }
    durable.channels.push(ProjectChannel {
        title_source: Default::default(),
        id: channel,
        project_id: project,
        title: "Investigation".into(),
        ordinal: 0,
        shared: false,
        cards: vec![file, first, second],
        focused: Some(first),
        checkout: None,
    });
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "project".into(),
        path.clone(),
        vec![crate::sidebar::SidebarWorktree::from_durable(
            crate::model::WorktreeId::new(),
            path.clone(),
            Some("main".into()),
        )],
        Vec::new(),
    ));
    app.workspace_model.projects.push(ModelProject {
        repository: path,
        name: "project".into(),
        kind: Default::default(),
        ordinal: 1,
    });
    app.refresh_sidebar_channels();
    drop(app.navigate_to_channel(channel));
    assert_eq!(app.durable.active_channel, Some(channel));
    Fixture {
        app,
        _directory: directory,
        channel,
        first,
        second,
    }
}

/// Deletes channel `id` as the person does from its row, with its sessions
/// closing as they should.
fn delete(app: &mut Cagents, id: ChannelId) {
    drop(app.handle_channel_ui(Action::Delete(id)));
    if app.channel_ui.modal_open() {
        drop(app.handle_channel_ui(Action::ConfirmDelete));
    }
    finish(app, id);
}

fn finish(app: &mut Cagents, id: ChannelId) {
    if app.channel_ui.closing_sessions(id) {
        let operation = app.channel_ui.close_operation(id);
        drop(app.handle_channel_ui(Action::SessionsClosed(id, operation, Ok(()))));
    }
    assert!(app.channel_ui.was_deleted(id));
    assert!(!app.durable.channels.iter().any(|channel| channel.id == id));
}

/// What the notice of a deletion offers.
fn offered(app: &Cagents) -> Option<NoticeAction> {
    let entry = app
        .notices
        .recent()
        .find(|entry| matches!(entry.notice.key, Some(NoticeKey::ChannelDeleted(_))))?;
    assert_eq!(entry.notice.message, "Deleted Investigation");
    let mut actions = app.logged_actions(entry);
    assert!(actions.len() <= 1);
    actions.pop()
}

fn undo(app: &mut Cagents) {
    let action = offered(app).expect("the deletion can be undone");
    assert_eq!(action.label, "Undo");
    drop(app.update(action.message));
}

fn shown_channel(app: &Cagents) -> &ProjectChannel {
    let id = app.durable.active_channel.expect("a channel is shown");
    app.durable
        .channels
        .iter()
        .find(|channel| channel.id == id)
        .unwrap()
}

fn conversation(app: &Cagents, card: CardId) -> Option<&str> {
    match &app.card_state(card).unwrap().kind {
        CardKind::Chat(session) => session.launch.session_id.as_deref(),
        _ => None,
    }
}

/// Undo gives back the name, the panes in their order at their widths, the
/// chats with what was typed in them, and the pane that was in front.
#[test]
fn undoing_a_deletion_brings_the_channel_back_as_it_was() {
    let Fixture {
        mut app,
        _directory,
        channel,
        first,
        ..
    } = fixture();
    write(&mut app, first, "Not sent yet");
    delete(&mut app, channel);
    assert!(app.kept_chat_entry(first).is_some());

    undo(&mut app);

    let back = shown_channel(&app).clone();
    assert_ne!(back.id, channel, "a deleted identity is never reused");
    assert_eq!(back.title, "Investigation");
    assert_eq!(back.cards.len(), 3);
    assert!(app.workspace.order().eq(back.cards.iter().copied()));
    assert!(matches!(
        app.card_state(back.cards[0]).unwrap().kind,
        CardKind::Repository(_)
    ));
    assert_eq!(conversation(&app, back.cards[1]), Some("first"));
    assert_eq!(conversation(&app, back.cards[2]), Some("second"));
    let widths: Vec<_> = back
        .cards
        .iter()
        .map(|card| app.card_state(*card).unwrap().width_fraction)
        .collect();
    assert_eq!(widths, [0.3, 0.4, 0.6]);
    assert_eq!(app.durable.focused, Some(back.cards[1]));
    assert!(
        app.kept_chat_entry(first).is_none() || app.reopen_pending(back.cards[1]),
        "the chat takes back what it had not sent, at the latest as it starts"
    );
    assert!(app.recently_closed.is_empty());
    assert!(offered(&app).is_none(), "it is undone once");
    assert!(app.channel_ui.undo.is_empty());
}

/// Nothing is offered where the deletion ended something for good.
#[test]
fn a_deletion_that_ends_something_for_good_offers_no_undo() {
    let working = |fixture: &mut Fixture| {
        fixture.app.sidebar_state.set_card_activity(
            fixture.second,
            Activity::new(Provider::Claude, ActivityState::Working),
        );
    };
    let terminal = |fixture: &mut Fixture| {
        let terminal = context_inspector_test_app(true).durable.cards[0].clone();
        let channel = fixture.channel;
        let durable = Arc::make_mut(&mut fixture.app.durable);
        durable
            .channels
            .iter_mut()
            .find(|row| row.id == channel)
            .unwrap()
            .cards
            .push(terminal.id);
        durable.cards.push(terminal);
    };
    let agent =
        |fixture: &mut Fixture| {
            fixture.app.workspace_model.agents.push(
                crate::agent_execution::Agent::fixture_placed_in(fixture.channel),
            );
        };
    let cases: [(&str, &dyn Fn(&mut Fixture)); 3] = [
        ("working", &working),
        ("terminal", &terminal),
        ("agent", &agent),
    ];
    for (case, change) in cases {
        let mut fixture = fixture();
        assert!(
            fixture.app.deletion_can_be_undone(fixture.channel),
            "{case}"
        );
        change(&mut fixture);
        assert!(
            !fixture.app.deletion_can_be_undone(fixture.channel),
            "{case}"
        );
        delete(&mut fixture.app, fixture.channel);
        assert!(offered(&fixture.app).is_none(), "{case}");
        assert!(fixture.app.channel_ui.undo.is_empty(), "{case}");
    }
}

/// Its confirmation doesn't promise Undo either.
#[test]
fn a_channel_whose_worktree_is_gone_cannot_be_undone() {
    let Fixture {
        mut app,
        _directory,
        channel,
        ..
    } = fixture();
    let listed = app.sidebar_model.projects[0].worktrees[0].path.clone();
    for (checkout, comes_back) in [(listed.join("gone"), false), (listed, true)] {
        Arc::make_mut(&mut app.durable)
            .channels
            .iter_mut()
            .find(|row| row.id == channel)
            .unwrap()
            .checkout = Some(checkout);
        assert_eq!(app.deletion_can_be_undone(channel), comes_back);
    }
}

/// Several channels chosen together say that they can't be brought back.
#[test]
fn a_channel_deleted_with_others_offers_no_undo() {
    let mut fixture = fixture();
    drop(fixture.app.delete_channel(fixture.channel));
    finish(&mut fixture.app, fixture.channel);
    assert!(offered(&fixture.app).is_none());
}

/// A deletion that failed leaves the channel, so it has nothing to undo.
#[test]
fn a_failed_deletion_offers_no_undo() {
    let mut fixture = fixture();
    let (app, channel) = (&mut fixture.app, fixture.channel);
    drop(app.handle_channel_ui(Action::Delete(channel)));
    drop(app.handle_channel_ui(Action::ConfirmDelete));
    assert!(app.channel_ui.undo.contains_key(&channel));
    let operation = app.channel_ui.close_operation(channel);
    drop(app.handle_channel_ui(Action::SessionsClosed(
        channel,
        operation,
        Err("the daemon is unreachable".into()),
    )));
    assert!(app.durable.channels.iter().any(|row| row.id == channel));
    assert!(offered(app).is_none());
    assert!(app.channel_ui.undo.is_empty());
}

/// A chat resumed by itself meanwhile stays where that put it, and only the
/// rest comes back. Other windows learn of the channel under its name.
#[test]
fn undo_leaves_a_chat_that_was_resumed_meanwhile() {
    let mut fixture = fixture();
    let (app, channel) = (&mut fixture.app, fixture.channel);
    let closed = app.card_state(fixture.second).unwrap().clone();
    delete(app, channel);
    let entry = super::super::super::resume_ui::closed_chat(&closed).unwrap();
    drop(app.resume_saved_conversation(entry));
    let resumed = app.durable.focused.unwrap();
    assert_eq!(conversation(app, resumed), Some("second"));

    let (send, published) = test_model_channel();
    app.workspace_model_tx = send;
    undo(app);

    let back = shown_channel(app).clone();
    assert_eq!(back.title, "Investigation");
    assert_eq!(back.cards.len(), 2);
    assert!(!back.cards.contains(&resumed));
    assert_eq!(conversation(app, back.cards[1]), Some("first"));
    assert!(
        std::iter::from_fn(|| published.try_recv().ok()).any(|edit| matches!(
            edit,
            ModelEdit::CreateChannel { id, title, .. }
                if id == back.id && title == "Investigation"
        ))
    );
}

/// In a list the person arranged, the channel goes back to its place rather
/// than to the top, where a new one shows.
#[test]
fn undo_returns_a_channel_to_its_place_in_an_arranged_sidebar() {
    let mut fixture = fixture();
    let (app, channel) = (&mut fixture.app, fixture.channel);
    let project = app.sidebar_model.projects[0].id;
    let [above, below] = ["Above", "Below"].map(|title| {
        app.create_channel(project, title.into(), Default::default(), None)
            .unwrap()
    });
    app.refresh_sidebar_channels();
    app.sidebar_model.projects[0].navigation_order = [above, channel, below]
        .map(NavigationItem::Channel)
        .to_vec();
    delete(app, channel);

    let (send, published) = test_model_channel();
    app.workspace_model_tx = send;
    undo(app);

    let back = shown_channel(app).id;
    let moved = std::iter::from_fn(|| published.try_recv().ok()).find_map(|edit| match edit {
        ModelEdit::ReorderNavigation { source, before, .. } => Some((source, before)),
        _ => None,
    });
    assert_eq!(
        moved,
        Some((
            NavigationItem::Channel(back),
            Some(NavigationItem::Channel(below))
        ))
    );
}

/// Undo is there only while the channel's project is, and goes with its
/// notice.
#[test]
fn undo_goes_with_the_project_and_with_the_notice() {
    let mut fixture = fixture();
    let app = &mut fixture.app;
    delete(app, fixture.channel);
    let projects = std::mem::take(&mut app.sidebar_model.projects);
    assert!(offered(app).is_none());
    app.sidebar_model.projects = projects;
    assert!(offered(app).is_some());

    app.resolve_notice(NoticeKey::ChannelDeleted(fixture.channel));
    let project = app.sidebar_model.projects[0].id;
    let empty = app
        .create_channel(project, "Investigation".into(), Default::default(), None)
        .unwrap();
    delete(app, empty);
    assert!(
        offered(app).is_some(),
        "an empty channel has its name to lose"
    );
    assert_eq!(
        app.channel_ui.undo.keys().copied().collect::<Vec<_>>(),
        [empty]
    );
}

/// The confirmation says when a deletion can be undone.
#[test]
fn the_confirmation_says_that_undo_brings_the_channel_back() {
    assert_eq!(
        undoable_closing_note(1),
        "This stops and closes a chat. Undo brings the channel back for a few seconds afterwards. \
         You can also open the chat again from Resume chat in the new tab (+) menu."
    );
    assert!(undoable_closing_note(2).starts_with("This stops and closes 2 chats. "));
}

fn dialog_labels(app: &Cagents) -> Vec<String> {
    let mut dialog = app
        .channel_dialog_view()
        .expect("delete channel confirmation dialog");
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    crate::app::tests::accessible_nodes(
        &mut dialog,
        &renderer,
        iced::Size::new(900.0, 700.0),
    )
    .into_iter()
    .flat_map(|node| {
        [
            node.node().label().map(str::to_owned),
            node.node().value().map(str::to_owned),
        ]
        .into_iter()
        .flatten()
    })
    .collect()
}

/// The confirmation dialog never promises Undo when `offer_channel_undo` or
/// `deletion_to_undo` cannot offer it.
#[test]
fn confirmation_promises_no_undo_when_unsent_unsettled_or_empty_unnamed() {
    // 1. A chat whose conversation has an unsettled background/refused close.
    {
        let mut fixture = fixture();
        let session = match &fixture.app.card_state(fixture.second).unwrap().kind {
            CardKind::Chat(session) => session.clone(),
            _ => unreachable!(),
        };
        Arc::make_mut(&mut fixture.app.durable)
            .stopping_chats
            .push(crate::model::StoppingChat {
                session,
                card: fixture.second,
                title: "second".into(),
                close_receipt: None,
                refused: Some("still running".into()),
                dismissed: false,
                stopped: false,
                device: None,
                kept_running: false,
            });
        assert!(!fixture.app.deletion_can_be_undone(fixture.channel));
        drop(fixture.app.handle_channel_ui(Action::Delete(fixture.channel)));
        let labels = dialog_labels(&fixture.app);
        assert!(labels.iter().any(|text| text == &closing_note(1, 2, 0)));
        assert!(!labels.iter().any(|text| text == &undoable_closing_note(2)));
        drop(fixture.app.handle_channel_ui(Action::ConfirmDelete));
        finish(&mut fixture.app, fixture.channel);
        assert!(offered(&fixture.app).is_none());
        assert!(fixture.app.channel_ui.undo.is_empty());
    }

    // 2. A chat with confirmed waiting queue entries kept on close.
    {
        let mut fixture = fixture();
        let session = match &fixture.app.card_state(fixture.second).unwrap().kind {
            CardKind::Chat(session) => session.clone(),
            _ => unreachable!(),
        };
        let message = chat::QueuedMessage::new("queued-1".into(), "Queued work".into());
        let key = crate::app::chat_ui::completed_queue_key(
            session.id,
            std::slice::from_ref(&message),
        )
        .unwrap();
        Arc::make_mut(&mut fixture.app.durable)
            .kept_chat_drafts
            .insert(
                fixture.second,
                crate::model::KeptChatDraft {
                    waiting: vec![message],
                    confirmed_waiting: Some(Box::new(crate::model::ConfirmedQueueSource {
                        confirmed_session: session.launch.session_id.clone(),
                        source: session,
                        account_scope: None,
                        fingerprint: Some(key.1),
                        direct_queue_ids: None,
                    })),
                    closed_at_unix_ms: unix_millis(),
                    ..Default::default()
                },
            );
        assert!(!fixture.app.deletion_can_be_undone(fixture.channel));
        drop(fixture.app.handle_channel_ui(Action::Delete(fixture.channel)));
        let labels = dialog_labels(&fixture.app);
        assert!(labels.iter().any(|text| text == &closing_note(1, 2, 0)));
        assert!(!labels.iter().any(|text| text == &undoable_closing_note(2)));
        drop(fixture.app.handle_channel_ui(Action::ConfirmDelete));
        finish(&mut fixture.app, fixture.channel);
        assert!(offered(&fixture.app).is_none());
        assert!(fixture.app.channel_ui.undo.is_empty());
    }

    // 3. An unnamed channel holding only an unused default chat.
    {
        let mut fixture = fixture();
        let app = &mut fixture.app;
        let project = app.sidebar_model.projects[0].id;
        let unnamed = app
            .create_channel(project, String::new(), Default::default(), None)
            .unwrap();
        app.settings.default_channel_pane = settings::DefaultPane::NativeChat;
        drop(app.show_channel_with_default(
            unnamed,
            true,
            TerminalStartIntent::Background,
            DurableChange::Navigation,
        ));
        let default_card = app.workspace.focused().unwrap();
        assert!(app.chat_is_unused_default(default_card));
        assert!(!app.deletion_can_be_undone(unnamed));
        drop(app.handle_channel_ui(Action::Delete(unnamed)));
        let labels = dialog_labels(app);
        assert!(labels.iter().any(|text| text == &closing_note(1, 1, 0)));
        assert!(!labels.iter().any(|text| text == &undoable_closing_note(1)));
    }
}

/// Undo cleans up temporary `recently_closed` entries (even for read-only
/// history or aborted reopens) and migrates `user_titles` without leaving
/// orphaned `CardId` keys.
#[test]
fn undo_cleans_up_recently_closed_and_migrates_user_titles() {
    // Normal reopen, read_history reopen, and aborted reopen together.
    let mut fixture = fixture();
    let app = &mut fixture.app;
    let file = shown_channel(app).cards[0];
    app.chrome_ui.user_titles.insert(file, "Notes".into());
    app.chrome_ui
        .user_titles
        .insert(fixture.first, "Custom chat".into());

    let history_dir = tempfile::tempdir().unwrap();
    let history_only =
        live_chat_in(app, Provider::Claude, history_dir.path(), Some("history-only"));
    app.chrome_ui
        .user_titles
        .insert(history_only, "History title".into());

    let gone_dir = tempfile::tempdir().unwrap();
    let aborted =
        live_chat_in(app, Provider::Codex, gone_dir.path(), Some("aborted-codex"));
    // Supply user_title from a peer view so it is not already in chrome_ui.user_titles.
    let mut aborted_pane =
        crate::workspace_model::views::Pane::from_card(app.card_state(aborted).unwrap(), None)
            .unwrap();
    aborted_pane.user_title = Some("Peer title".into());
    app.workspace_model.views.push(crate::workspace_model::views::View {
        scope: crate::workspace_model::views::Scope::Channel(fixture.channel),
        revision: 1,
        panes: vec![aborted_pane],
        retired: Vec::new(),
        chat_pane_successions: Vec::new(),
    });

    delete(app, fixture.channel);
    drop(history_dir);
    drop(gone_dir);

    undo(app);

    let back = shown_channel(app).clone();
    assert_eq!(back.cards.len(), 4);
    assert_eq!(
        app.chrome_ui.user_titles.get(&back.cards[0]).map(String::as_str),
        Some("Notes")
    );
    assert_eq!(
        app.chrome_ui.user_titles.get(&back.cards[1]).map(String::as_str),
        Some("Custom chat")
    );
    let reopened_history = back
        .cards
        .iter()
        .copied()
        .find(|&card| conversation(app, card) == Some("history-only"))
        .expect("read-history chat reopened");
    assert_eq!(
        app.chrome_ui.user_titles.get(&reopened_history).map(String::as_str),
        Some("History title")
    );
    assert!(!app.chrome_ui.user_titles.contains_key(&file));
    assert!(!app.chrome_ui.user_titles.contains_key(&fixture.first));
    assert!(!app.chrome_ui.user_titles.contains_key(&history_only));
    assert!(!app.chrome_ui.user_titles.contains_key(&aborted));
    assert!(app.recently_closed.is_empty());
}

/// Non-default empty unstarted chats (with picked settings or a manual title)
/// come back on Undo alongside other panes, while one whose kept draft was
/// already reopened separately is not duplicated.
#[test]
fn undo_keeps_non_default_empty_unstarted_chats_and_skips_reopened_drafts() {
    use cagents_ui_transcript::chat_ui::draft_choice;

    // 1. Empty non-default unstarted chats with picked model / manual title.
    {
        let mut fixture = fixture();
        let app = &mut fixture.app;
        drop(app.observe_listed_models(
            Provider::Claude,
            vec![chat::Model {
                id: "other-model".into(),
                label: "other-model".into(),
                reasoning: vec!["low".into()],
            }],
            None,
        ));

        drop(app.workspace.focus(fixture.second));
        drop(app.update(Message::ChromeUi(chrome_ui::Action::Launch(
            chrome_ui::NewTab::Thread,
        ))));
        let picked = app.workspace.focused().unwrap();
        assert_ne!(picked, fixture.first);
        assert_ne!(picked, fixture.second);
        let target = crate::app::chat_ui::tests::chat_runtime(app, picked).target;
        drop(app.update(Message::ChatUi(crate::app::chat_ui::Action::DraftModel(
            target,
            Provider::Claude,
            Some("other-model".into()),
        ))));
        drop(app.update(Message::ChatUi(crate::app::chat_ui::Action::Reasoning(
            target,
            "other-model".into(),
            Some("low".into()),
        ))));
        app.chrome_ui.user_titles.insert(picked, "Plan".into());
        Arc::make_mut(&mut app.durable)
            .cards
            .iter_mut()
            .find(|card| card.id == picked)
            .unwrap()
            .width_fraction = 0.55;

        drop(app.update(Message::ChromeUi(chrome_ui::Action::Launch(
            chrome_ui::NewTab::Thread,
        ))));
        let named = app.workspace.focused().unwrap();
        app.chrome_ui.user_titles.insert(named, "Scratch".into());

        delete(app, fixture.channel);
        assert!(app.kept_chat_entry(picked).is_none());
        assert!(app.kept_chat_entry(named).is_none());

        undo(app);

        let back = shown_channel(app).clone();
        assert_eq!(back.cards.len(), 5);
        let reopened_picked = back.cards[3];
        let reopened_named = back.cards[4];
        let picked_session = match &app.card_state(reopened_picked).unwrap().kind {
            CardKind::Chat(session) => session,
            _ => unreachable!(),
        };
        assert_eq!(
            draft_choice::get(picked_session),
            Some((Some("other-model".into()), Some("low".into())))
        );
        assert_eq!(
            app.card_state(reopened_picked).unwrap().width_fraction,
            0.55
        );
        assert_eq!(
            app.chrome_ui
                .user_titles
                .get(&reopened_picked)
                .map(String::as_str),
            Some("Plan")
        );
        assert_eq!(
            app.chrome_ui
                .user_titles
                .get(&reopened_named)
                .map(String::as_str),
            Some("Scratch")
        );
        assert!(!app.chrome_ui.user_titles.contains_key(&picked));
        assert!(!app.chrome_ui.user_titles.contains_key(&named));
        assert!(app.recently_closed.is_empty());
    }

    // 2. An unstarted chat with unsent text that was already reopened via
    // Resume chat before Undo is skipped rather than duplicated.
    {
        let mut fixture = fixture();
        let app = &mut fixture.app;
        drop(app.workspace.focus(fixture.second));
        drop(app.update(Message::ChromeUi(chrome_ui::Action::Launch(
            chrome_ui::NewTab::Thread,
        ))));
        let draft = app.workspace.focused().unwrap();
        write(app, draft, "Unsent draft");
        delete(app, fixture.channel);
        let entry = app.kept_chat_entry(draft).expect("draft was kept");
        drop(app.reopen_kept_chat(entry));
        assert!(app.kept_chat_entry(draft).is_none());

        undo(app);

        let back = shown_channel(app).clone();
        assert_eq!(back.cards.len(), 3);
        assert!(app.recently_closed.is_empty());
    }
}
