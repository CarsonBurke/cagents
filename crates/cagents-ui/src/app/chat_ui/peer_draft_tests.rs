//! A window already showing a shared draft when another window sends its first
//! message has to end up attached to that conversation, not left on a draft
//! that offers to start it again.
use super::tests::assert_send_refusal;
use super::*;
use crate::app::NoticeKey;
use crate::app::workspace_model_sync::{ModelUpdate, test_server};
use crate::workspace_model::views::{Change, Pane, Scope, View};

struct Peer {
    app: Cagents,
    _directory: tempfile::TempDir,
    channel: crate::model::ChannelId,
    card: CardId,
    draft: chat::Session,
}

fn draft_session(directory: &std::path::Path) -> chat::Session {
    chat::Session {
        id: TerminalId::new(),
        proof: None,
        terminal: None,
        native_continuity: Default::default(),
        owned_codex_listener: None,
        launch: chat::Launch {
            provider: Provider::Claude,
            session_id: None,
            recipe: LaunchRecipe {
                program: "claude".into(),
                arguments: vec![],
                working_directory: directory.to_owned(),
                unset_environment: Default::default(),
                environment: Default::default(),
            },
            draft_model: None,
        },
    }
}

fn started(session: &chat::Session) -> chat::Session {
    let mut started = session.clone();
    started.launch.session_id = Some("provider-conversation".into());
    assert!(!started.is_unstarted());
    started
}

fn project(
    app: &mut Cagents,
    channel: crate::model::ChannelId,
    card: CardId,
    kind: CardKind,
) -> Task<Message> {
    let view = app
        .workspace_model
        .views
        .iter_mut()
        .find(|view| view.scope == Scope::Channel(channel))
        .unwrap();
    view.revision += 1;
    view.panes = vec![Pane {
        id: card,
        title: "Shared".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 1.0,
        scope: None,
        kind,
    }];
    app.reconcile_shared_views()
}

fn draft_runtime(app: &Cagents, card: CardId) -> &Runtime {
    match app.cards.get(&card) {
        Some(CardRuntime::Chat(runtime)) if runtime.is_draft() => runtime,
        _ => panic!("expected a draft runtime"),
    }
}

/// Opens a shared channel, with no panes yet.
fn shared_channel(app: &mut Cagents) -> crate::model::ChannelId {
    let channel = crate::model::ChannelId::new();
    Arc::make_mut(&mut app.durable)
        .channels
        .push(crate::model::ProjectChannel {
            id: channel,
            project_id: crate::model::ProjectId::new(),
            title: String::new(),
            title_source: Default::default(),
            ordinal: 1,
            shared: true,
            cards: vec![],
            focused: None,
            checkout: None,
        });
    Arc::make_mut(&mut app.durable).active_channel = Some(channel);
    app.workspace_model.identity = uuid::Uuid::new_v4();
    app.workspace_model.sequence = 1;
    // The registry lists every project its channels belong to; closing a
    // shared pane checks its source against that.
    app.workspace_model
        .projects
        .push(crate::workspace_model::ModelProject {
            repository: std::path::PathBuf::from("/repo/.git"),
            name: "repo".into(),
            kind: Default::default(),
            ordinal: 1,
        });
    app.workspace_model
        .channels
        .push(crate::workspace_model::ModelChannel {
            id: channel,
            repository: std::path::PathBuf::from("/repo/.git"),
            title: String::new(),
            title_source: Default::default(),
            ordinal: 1,
            checkout: None,
            internal: false,
            agent_title: None,
        });
    app.workspace_model.views.push(View {
        revision: 1,
        ..View::empty(channel)
    });
    app.acknowledge_view_edit(Scope::Channel(channel), None);
    channel
}

/// A window showing a draft that another window published.
fn peer() -> Peer {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.workspace.resize_viewport(1280.0);
    let directory = tempfile::tempdir().unwrap();
    let channel = shared_channel(&mut app);
    let card = CardId::new();
    let draft = draft_session(directory.path());
    drop(project(
        &mut app,
        channel,
        card,
        CardKind::Chat(draft.clone()),
    ));
    draft_runtime(&app, card);
    Peer {
        app,
        _directory: directory,
        channel,
        card,
        draft,
    }
}

fn write(app: &mut Cagents, card: CardId, text: &str) {
    let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) else {
        panic!("expected a chat runtime");
    };
    runtime.replace_draft(text_editor::Content::with_text(text));
}

#[test]
fn a_draft_attaches_when_another_window_starts_its_conversation() {
    let mut peer = peer();
    write(&mut peer.app, peer.card, "not sent yet");
    let accepted = started(&peer.draft);

    drop(project(
        &mut peer.app,
        peer.channel,
        peer.card,
        CardKind::Chat(accepted.clone()),
    ));

    assert!(
        peer.app.chat_start_matches(peer.card, &accepted),
        "the window must connect to the running conversation"
    );
    assert!(matches!(
        peer.app.cards.get(&peer.card),
        Some(CardRuntime::Loading)
    ));
    assert!(peer.app.chat_ui.retiring.is_empty());
    assert!(peer.app.shared_views.attached.contains(&peer.card));
    assert_eq!(
        peer.app.chat_ui.drafts.get(&peer.card).map(String::as_str),
        Some("not sent yet"),
        "what this window wrote is for the attached conversation's composer"
    );
}

/// The trap in attaching in place: a failed start of a draft runtime counts as
/// this window's own first send, which retires what it started.
#[test]
fn failing_to_attach_never_retires_the_other_windows_conversation() {
    let mut peer = peer();
    let accepted = started(&peer.draft);
    drop(project(
        &mut peer.app,
        peer.channel,
        peer.card,
        CardKind::Chat(accepted),
    ));
    let target = match peer.app.chat_ui.phases.get(&peer.card) {
        Some(Phase::Starting(attempt)) => attempt.target,
        _ => panic!("expected an attachment under way"),
    };

    drop(peer.app.handle_chat_ui(Action::Ready(
        target,
        Ready(Arc::new(Mutex::new(Some(Err(chat::StartFailure::retry(
            "the daemon went away".to_string(),
        )))))),
    )));

    assert!(peer.app.chat_ui.retiring.is_empty());
    assert!(matches!(
        peer.app.cards.get(&peer.card),
        Some(CardRuntime::Chat(runtime)) if runtime.never_attached()
    ));
    assert!(peer.app.card_state(peer.card).unwrap().existence.is_open());
}

#[test]
fn what_this_window_wrote_survives_the_other_windows_send() {
    let mut peer = peer();
    write(&mut peer.app, peer.card, "not sent yet");
    // Sending gives the shared draft a new identity before it is accepted.
    let candidate = draft_session(&peer.draft.launch.recipe.working_directory);

    drop(project(
        &mut peer.app,
        peer.channel,
        peer.card,
        CardKind::Chat(candidate.clone()),
    ));
    assert_eq!(
        draft_runtime(&peer.app, peer.card).unsent_text(),
        "not sent yet"
    );

    let accepted = started(&candidate);
    drop(project(
        &mut peer.app,
        peer.channel,
        peer.card,
        CardKind::Chat(accepted.clone()),
    ));
    assert!(peer.app.chat_start_matches(peer.card, &accepted));
    assert_eq!(
        peer.app.chat_ui.drafts.get(&peer.card).map(String::as_str),
        Some("not sent yet")
    );
}

#[test]
fn a_window_starting_the_draft_itself_keeps_its_own_start() {
    let mut peer = peer();
    let own = peer.draft.clone();
    let target = draft_runtime(&peer.app, peer.card).target;
    peer.app.chat_ui.phases.insert(
        peer.card,
        Phase::Starting(Box::new(Attempt {
            target,
            intent: chat::Intent::Start,
            session: own.clone(),
            recovery: None,
            disconnect: None,
            upgrade_committed: false,
            upgrade_unsaved: false,
            shared_attachment: None,
            reopening_admission: None,
            behind: None,
            resume_committed: false,
        })),
    );

    drop(project(
        &mut peer.app,
        peer.channel,
        peer.card,
        CardKind::Chat(started(&own)),
    ));

    assert!(peer.app.chat_is_draft(peer.card));
    assert!(peer.app.chat_start_matches(peer.card, &own));
}

fn attach_started(peer: &mut Peer) -> chat::Session {
    let accepted = started(&peer.draft);
    drop(project(
        &mut peer.app,
        peer.channel,
        peer.card,
        CardKind::Chat(accepted.clone()),
    ));
    assert!(peer.app.chat_start_matches(peer.card, &accepted));
    accepted
}

fn attempt_target(peer: &Peer) -> Target {
    match peer.app.chat_ui.phases.get(&peer.card) {
        Some(Phase::Starting(attempt)) => attempt.target,
        _ => panic!("expected an attachment under way"),
    }
}

#[test]
fn a_peers_retained_resume_keeps_this_windows_unsent_draft() {
    use crate::workspace_model::{
        ModelEdit,
        delta::{ChatTransferSource, EditEffects, ViewRevision},
        views::ChatPaneSuccession,
    };

    // The last case: this window asked for another account as well, and the
    // other window's change came first.
    for (proven, moving) in [(false, false), (true, false), (true, true)] {
        let mut peer = peer();
        let mut stopped = started(&peer.draft);
        stopped.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        stopped.native_continuity = chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
        let handle = ClientHandle::fixture(
            stopped.clone(),
            Snapshot {
                session_id: stopped.launch.session_id.clone(),
                exited: true,
                ..Snapshot::default()
            },
        );
        stopped.proof = handle.proof();
        drop(project(
            &mut peer.app,
            peer.channel,
            peer.card,
            CardKind::Chat(stopped.clone()),
        ));
        let attach = attempt_target(&peer);
        drop(peer.app.handle_chat_ui(Action::Ready(
            attach,
            Ready(Arc::new(Mutex::new(Some(Ok(Arc::new(handle)))))),
        )));
        assert_eq!(
            super::tests::chat_runtime(&peer.app, peer.card).session,
            stopped
        );
        write(&mut peer.app, peer.card, "Keep this unsent note");
        const FILE: &str = "/project/draft.txt";
        let Some(CardRuntime::Chat(runtime)) = peer.app.cards.get_mut(&peer.card) else {
            unreachable!("the stopped chat attached");
        };
        runtime.replace_attachments(vec![Attachment::file(FILE)]);
        runtime.restore_answers(vec![crate::model::UnsentAnswer {
            chat: stopped.id,
            request: "1".into(),
            field: "report".into(),
            asked: String::new(),
            values: vec!["second".into()],
            typed: None,
            sent: false,
        }]);
        let refused = moving.then(|| {
            let target = peer.app.chat_ui.next_target(peer.card);
            peer.app.chat_ui.phases.insert(
                peer.card,
                Phase::Starting(Box::new(Attempt {
                    target,
                    intent: chat::Intent::Restore,
                    session: stopped.account_successor(),
                    disconnect: None,
                    upgrade_committed: false,
                    upgrade_unsaved: false,
                    resume_committed: false,
                    shared_attachment: None,
                    reopening_admission: None,
                    behind: None,
                    recovery: Some(AccountRecovery {
                        source: stopped.clone(),
                        committed: false,
                        submit: None,
                    }),
                })),
            );
            target
        });

        let mut resumed = stopped.clone();
        resumed.id = TerminalId::new();
        let ancestor = chat::Session {
            id: TerminalId::new(),
            ..stopped.clone()
        };
        let scope = Scope::Channel(peer.channel);
        let view = peer
            .app
            .workspace_model
            .views
            .iter_mut()
            .find(|view| view.scope == scope)
            .unwrap();
        view.chat_pane_successions.push(ChatPaneSuccession {
            pane: peer.card,
            previous: ancestor.id,
            current: stopped.id,
        });
        let before = view.panes[0].clone();
        let pane = Pane {
            kind: CardKind::Chat(resumed.clone()),
            ..before.clone()
        };
        let revision = view.revision;
        let edit = ModelEdit::ChangeView {
            scope: scope.clone(),
            expected_revision: revision,
            operation: uuid::Uuid::new_v4(),
            change: Change::Update { before, pane },
        };
        let update = test_server::observed(
            &peer.app.workspace_model,
            peer.app.workspace_model.sequence + 1,
            edit,
            EditEffects {
                views: vec![ViewRevision {
                    scope,
                    before: Some(revision),
                    after: Some(revision + 1),
                }],
                chat_transfer_source: proven.then(|| {
                    Box::new(ChatTransferSource {
                        previous: stopped.id,
                        current: resumed.clone(),
                    })
                }),
                ..EditEffects::default()
            },
        );
        drop(peer.app.apply_workspace_model_update(update));
        assert_eq!(
            peer.app
                .workspace_model
                .chat_pane_keeps_draft(peer.card, &ancestor, &resumed),
            proven
        );
        if proven {
            let answers = &peer.app.chat_ui.unsent_answers;
            assert_eq!(answers.len(), 1);
            assert_eq!(answers[0].chat, resumed.id);
        }
        let attached = attempt_target(&peer);
        if let Some(refused) = refused {
            assert_ne!(attached, refused, "the chat that goes on is attached");
            drop(peer.app.handle_chat_ui(Action::Ready(
                refused,
                Ready(Arc::new(Mutex::new(Some(Err(chat::StartFailure::retry(
                    "The conversation changed",
                )))))),
            )));
            assert_eq!(attempt_target(&peer), attached);
        }
        let handle = ClientHandle::fixture(
            resumed.clone(),
            Snapshot {
                session_id: resumed.launch.session_id.clone(),
                ready: true,
                ..Snapshot::default()
            },
        );
        drop(peer.app.handle_chat_ui(Action::Ready(
            attached,
            Ready(Arc::new(Mutex::new(Some(Ok(Arc::new(handle)))))),
        )));
        let runtime = super::tests::chat_runtime(&peer.app, peer.card);
        assert_eq!(runtime.session.id, resumed.id);
        assert_eq!(
            runtime.composer.text(),
            if proven { "Keep this unsent note" } else { "" }
        );
        assert_eq!(
            runtime.attachments,
            if proven {
                vec![Attachment::file(FILE)]
            } else {
                vec![]
            }
        );
    }
}

fn queued_message(text: &str) -> chat::QueuedMessage {
    chat::QueuedMessage::new(format!("queued-{text}"), text.into())
}

/// Attaches the window to a conversation whose provider holds `queued`, with a
/// draft written, and asks for each of them back as Up does.
fn taking_back(
    peer: &mut Peer,
    queued: &[chat::QueuedMessage],
) -> (chat::Session, Arc<ClientHandle>) {
    let mut open = started(&peer.draft);
    open.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    let handle = Arc::new(ClientHandle::fixture(open.clone(), named(&open)));
    open.proof = handle.proof();
    drop(project(
        &mut peer.app,
        peer.channel,
        peer.card,
        CardKind::Chat(open.clone()),
    ));
    let target = attempt_target(peer);
    connect(peer, &handle);
    super::tests::publish(&mut peer.app, target, &handle, |snapshot| {
        snapshot.capabilities.queue_remove = true;
        snapshot.queued_messages = queued.to_vec();
    });
    write(&mut peer.app, peer.card, "draft");
    for _ in queued {
        drop(
            peer.app
                .handle_chat_ui(Action::TakeBackQueued(target, None)),
        );
    }
    let runtime = super::tests::chat_runtime(&peer.app, peer.card);
    assert!(
        queued
            .iter()
            .all(|message| runtime.is_recalling(&message.id))
    );
    (open, handle)
}

/// What a provider that opened `session` first shows.
fn named(session: &chat::Session) -> Snapshot {
    Snapshot {
        session_id: session.launch.session_id.clone(),
        ready: true,
        ..Snapshot::default()
    }
}

/// Answers the attachment under way with `handle`.
fn connect(peer: &mut Peer, handle: &Arc<ClientHandle>) {
    let target = attempt_target(peer);
    drop(peer.app.handle_chat_ui(Action::Ready(
        target,
        Ready(Arc::new(Mutex::new(Some(Ok(Arc::clone(handle)))))),
    )));
}

/// The pane goes on from `previous` in another session, not attached here yet.
fn goes_on(peer: &mut Peer, previous: &chat::Session) -> chat::Session {
    let mut successor = previous.clone();
    successor.id = TerminalId::new();
    peer.app.workspace_model.views[0]
        .chat_pane_successions
        .push(crate::workspace_model::views::ChatPaneSuccession {
            pane: peer.card,
            previous: previous.id,
            current: successor.id,
        });
    drop(project(
        &mut peer.app,
        peer.channel,
        peer.card,
        CardKind::Chat(successor.clone()),
    ));
    successor
}

/// A message on its way back as its chat goes on in another session, an account
/// change say, comes back there once, and says that the agent may have it where
/// nothing told. One that the other session still holds stays queued. That one
/// may itself have ended, which says nothing of a message it never had.
#[test]
fn a_message_on_its_way_back_follows_its_chat_to_a_successor() {
    use super::tests::{chat_runtime, republish};
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Last {
        /// The connection went before the provider's answer.
        Unanswered,
        /// It let go of the message, which nothing here had looked at yet.
        LetGo,
        /// It ended with the message in its queue.
        Ended,
    }
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Successor {
        Works,
        /// It holds the message.
        Holds,
        /// It ended with nothing queued, heard before it attaches here.
        EndedBefore,
        /// The same, heard after.
        EndedAfter,
        /// It ended with the message in its queue.
        EndedHolding,
    }
    let message = queued_message("still waiting");
    for (last, next, text, doubted) in [
        (
            Last::Unanswered,
            Successor::Works,
            "still waiting\ndraft",
            true,
        ),
        (Last::Unanswered, Successor::Holds, "draft", false),
        (
            Last::Unanswered,
            Successor::EndedBefore,
            "still waiting\ndraft",
            true,
        ),
        (
            Last::Unanswered,
            Successor::EndedAfter,
            "still waiting\ndraft",
            true,
        ),
        (
            Last::Unanswered,
            Successor::EndedHolding,
            "still waiting\ndraft",
            true,
        ),
        (Last::LetGo, Successor::Works, "still waiting\ndraft", false),
        (Last::Ended, Successor::Works, "still waiting\ndraft", true),
    ] {
        let case = format!("{last:?} {next:?}");
        let mut peer = peer();
        let (open, handle) = taking_back(&mut peer, std::slice::from_ref(&message));
        match last {
            Last::Unanswered => {}
            Last::LetGo => republish(&handle, |snapshot| {
                snapshot.queued_messages.clear();
                snapshot.queue_removals.push(chat::QueueRemoval {
                    id: message.id.clone(),
                    removed: true,
                });
            }),
            Last::Ended => republish(&handle, |snapshot| snapshot.exited = true),
        }
        handle.disconnect_for_test();

        let successor = goes_on(&mut peer, &open);
        let target = attempt_target(&peer);
        let mut reopened = named(&successor);
        if next == Successor::Holds {
            reopened.queued_messages = vec![message.clone()];
        }
        let handle = Arc::new(ClientHandle::fixture(successor.clone(), reopened));
        let ended = |messages| {
            let mut source = successor.clone();
            source.proof = handle.proof();
            Action::Wake(
                target,
                Wake::CompletedQueue {
                    source: Box::new(source),
                    messages,
                    current: true,
                },
            )
        };
        match next {
            Successor::EndedBefore => drop(peer.app.handle_chat_ui(ended(Vec::new()))),
            Successor::EndedHolding => {
                drop(peer.app.handle_chat_ui(ended(vec![message.clone()])));
            }
            _ => {}
        }
        connect(&mut peer, &handle);
        if next == Successor::EndedAfter {
            drop(peer.app.handle_chat_ui(ended(Vec::new())));
        }
        let runtime = chat_runtime(&peer.app, peer.card);
        assert_eq!(runtime.session.id, successor.id, "{case}");
        assert_eq!(
            runtime.complete_exit_queue,
            !matches!(next, Successor::Works | Successor::Holds),
            "{case}"
        );
        assert_eq!(runtime.composer.text().trim(), text, "{case}");
        assert_eq!(
            runtime
                .restored_waiting
                .as_ref()
                .map(|notice| (notice.count, notice.delivery)),
            doubted.then_some((1, RecoveredDelivery::Uncertain)),
            "{case}"
        );
    }
}

/// Up asks for the last one first, and they come back in the order they waited.
#[test]
fn messages_on_their_way_back_reach_a_successor_in_order() {
    let mut peer = peer();
    let queued = ["one", "two"].map(queued_message);
    let (open, handle) = taking_back(&mut peer, &queued);
    handle.disconnect_for_test();
    let successor = goes_on(&mut peer, &open);
    let shown = named(&successor);
    connect(
        &mut peer,
        &Arc::new(ClientHandle::fixture(successor, shown)),
    );
    let runtime = super::tests::chat_runtime(&peer.app, peer.card);
    assert_eq!(runtime.composer.text().trim(), "one\ntwo\ndraft");
}

/// The queue a chat ended with settles what was saved of it, but for a message
/// that was asked back and that it doesn't name.
#[test]
fn an_ended_queue_settles_all_but_what_was_asked_back() {
    let mut peer = peer();
    let card = peer.card;
    let mut session = started(&peer.draft);
    session.proof = ClientHandle::fixture(session.clone(), named(&session)).proof();
    peer.app.cards.remove(&card);
    let messages = ["delivered", "asked back", "returned"].map(queued_message);
    let returned = messages[2].clone();
    peer.app.chat_ui.waiting.insert(
        card,
        SavedQueue {
            returning: messages[1..].iter().map(|it| it.id.clone()).collect(),
            messages: messages.to_vec(),
            stopped: true,
            ..SavedQueue::default()
        },
    );
    let receipt = CompletedChatQueue::new(session, vec![returned], true).unwrap();
    drop(
        peer.app
            .restore_completed_chat_queues(card, vec![receipt], true),
    );
    assert_eq!(
        peer.app.chat_ui.waiting[&card].messages,
        [queued_message("asked back")]
    );
    assert_eq!(peer.app.chat_ui.drafts[&card].trim(), "returned");
}

/// The queue goes with the chat to its terminal, a message on its way back
/// with it, whether or not the provider had let go of it.
#[test]
fn a_message_on_its_way_back_waits_while_the_chat_is_a_terminal() {
    for let_go in [false, true] {
        let mut peer = peer();
        let message = queued_message("still waiting");
        let (open, handle) = taking_back(&mut peer, std::slice::from_ref(&message));
        if let_go {
            super::tests::republish(&handle, |snapshot| {
                snapshot.queued_messages.clear();
                snapshot.queue_removals.push(chat::QueueRemoval {
                    id: message.id.clone(),
                    removed: true,
                });
            });
        }
        handle.disconnect_for_test();
        let CardKind::Terminal(mut terminal) = crate::app::tests::terminal_card_state().kind else {
            unreachable!()
        };
        terminal.launch = open
            .launch
            .terminal_recipe()
            .expect("the chat has a terminal");
        drop(project(
            &mut peer.app,
            peer.channel,
            peer.card,
            CardKind::Terminal(terminal),
        ));
        let mut back = open.clone();
        back.id = TerminalId::new();
        back.proof = None;
        drop(project(
            &mut peer.app,
            peer.channel,
            peer.card,
            CardKind::Chat(back.clone()),
        ));
        let shown = named(&back);
        connect(&mut peer, &Arc::new(ClientHandle::fixture(back, shown)));
        let runtime = super::tests::chat_runtime(&peer.app, peer.card);
        assert_eq!(
            runtime.composer.text().trim(),
            "still waiting\ndraft",
            "let_go={let_go}"
        );
        assert_eq!(runtime.restored_waiting.is_some(), !let_go);
    }
}

/// The daemon saves an agent's pane with its new process before it answers the
/// account change that a send asked for. The message still goes, and one whose
/// answer was lost stays with the conversation.
#[test]
fn a_send_that_changes_account_survives_its_pane_changing_before_the_answer() {
    use super::tests::{
        account_commit_reply, chat_runtime, chat_runtime_attempt, fixture_handle, flush_session,
        limited_automatic_chat, open_session_at,
    };
    const THREAD: &str = super::tests::KNOWN_THREAD;
    for answered in [true, false] {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.workspace.resize_viewport(1280.0);
        let directory = tempfile::tempdir().unwrap();
        open_session_at(
            &mut app,
            directory.path().join("state.sqlite3"),
            "account-change",
        );
        let channel = shared_channel(&mut app);
        let (card, target) = limited_automatic_chat(&mut app, "Carry this over");
        let source = app.card_state(card).unwrap().kind.clone();
        drop(project(&mut app, channel, card, source.clone()));
        assert_eq!(chat_runtime(&app, card).target, target);
        app.persist();
        flush_session(&app);
        // The registry answered this window's edits long before the send.
        app.shared_views.pending.clear();

        drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
        assert!(app.chat_account_move_pending(card));
        let switch = chat_runtime_attempt(&app, card);
        let handle = fixture_handle(&app, card, Some(THREAD));
        let moved = handle.session();
        let CardKind::Chat(original) = &source else {
            unreachable!("the pane shows the chat");
        };
        app.workspace_model.views[0].chat_pane_successions.push(
            crate::workspace_model::views::ChatPaneSuccession {
                pane: card,
                previous: original.id,
                current: moved.id,
            },
        );
        drop(project(
            &mut app,
            channel,
            card,
            CardKind::Chat(moved.clone()),
        ));
        assert_eq!(chat_runtime_attempt(&app, card), switch, "it still waits");
        assert_eq!(app.card_state(card).unwrap().kind, source);

        if answered {
            let saved = app.update(Message::ChatUi(Action::Ready(
                switch,
                Ready(Arc::new(Mutex::new(Some(Ok(handle))))),
            )));
            drop(app.update(account_commit_reply(saved)));
            assert_eq!(
                chat_runtime(&app, card)
                    .commands
                    .in_flight()
                    .and_then(|pending| pending.sent.as_deref())
                    .map(str::trim),
                Some("Carry this over")
            );
        } else {
            super::tests::answer_start(
                &mut app,
                switch,
                Err(chat::StartFailure {
                    recovery: chat::Recovery::Unresponsive,
                    message: "The connection ended".into(),
                }),
            );
            let attach = chat_runtime_attempt(&app, card);
            assert_ne!(attach, switch);
            super::tests::answer_start(&mut app, attach, Ok(handle));
            assert_eq!(
                chat_runtime(&app, card).composer.text().trim(),
                "Carry this over"
            );
        }
        assert!(!app.chat_start_pending(card));
        assert_eq!(chat_runtime(&app, card).session.id, moved.id);
        assert_eq!(
            app.card_state(card).unwrap().kind,
            CardKind::Chat(moved.clone())
        );
    }
}

/// The question a chat asked goes with it to the terminal, so what was typed
/// for it here is kept with the draft, and the secret beside it is not.
#[test]
fn a_peers_switch_to_the_terminal_keeps_the_answer_begun_here() {
    use super::unsent_answers::tests::{assert_secret_is_nowhere, begin, type_secret};

    let mut peer = peer();
    let mut open = started(&peer.draft);
    open.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    let snapshot = Snapshot {
        session_id: open.launch.session_id.clone(),
        ready: true,
        ..Snapshot::default()
    };
    let handle = ClientHandle::fixture(open.clone(), snapshot.clone());
    open.proof = handle.proof();
    drop(project(
        &mut peer.app,
        peer.channel,
        peer.card,
        CardKind::Chat(open.clone()),
    ));
    let attach = attempt_target(&peer);
    drop(peer.app.handle_chat_ui(Action::Ready(
        attach,
        Ready(Arc::new(Mutex::new(Some(Ok(Arc::new(handle)))))),
    )));
    begin(&mut peer.app, peer.card);
    type_secret(&mut peer.app, peer.card);

    let CardKind::Terminal(mut terminal) = crate::app::tests::terminal_card_state().kind else {
        unreachable!()
    };
    terminal.launch = open
        .launch
        .terminal_recipe()
        .expect("the chat has a terminal");
    let source = terminal.id;
    drop(project(
        &mut peer.app,
        peer.channel,
        peer.card,
        CardKind::Terminal(terminal),
    ));
    let origin = peer
        .app
        .terminal_return_draft(source, Some(&open))
        .expect("the words are kept with their conversation");
    assert_eq!(
        peer.app.durable.kept_chat_drafts[&origin].text,
        "It has the trace"
    );
    assert!(peer.app.chat_ui.unsent_answers.is_empty());
    assert_secret_is_nowhere(&mut peer.app);

    // Once it is a chat again they are in its message box.
    let mut back = open.clone();
    back.id = TerminalId::new();
    back.proof = None;
    drop(project(
        &mut peer.app,
        peer.channel,
        peer.card,
        CardKind::Chat(back.clone()),
    ));
    let attach = attempt_target(&peer);
    let handle = ClientHandle::fixture(back, snapshot);
    drop(peer.app.handle_chat_ui(Action::Ready(
        attach,
        Ready(Arc::new(Mutex::new(Some(Ok(Arc::new(handle)))))),
    )));
    assert_eq!(
        super::tests::chat_runtime(&peer.app, peer.card)
            .composer
            .text(),
        "It has the trace"
    );
}

/// Another window switches the chat to its terminal and back. What is typed
/// here returns with its conversation, and never opens in another one that the
/// terminal went on to.
#[test]
fn a_peers_switch_to_the_terminal_and_back_keeps_this_windows_unsent_draft() {
    const FILE: &str = "/tmp/notes.txt";
    enum Here {
        Connected,
        /// The chat isn't connected yet, so its text waits for the pane.
        Connecting,
        /// This window still shows the draft the chat was started from.
        Draft,
    }
    for (here, same) in [
        (Here::Connected, true),
        (Here::Connected, false),
        (Here::Connecting, true),
        (Here::Connecting, false),
        (Here::Draft, true),
        (Here::Draft, false),
    ] {
        let mut peer = peer();
        let mut open = started(&peer.draft);
        open.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        let handle = ClientHandle::fixture(
            open.clone(),
            Snapshot {
                session_id: open.launch.session_id.clone(),
                ready: true,
                ..Snapshot::default()
            },
        );
        open.proof = handle.proof();
        if !matches!(here, Here::Draft) {
            drop(project(
                &mut peer.app,
                peer.channel,
                peer.card,
                CardKind::Chat(open.clone()),
            ));
        }
        if matches!(here, Here::Connected) {
            let attach = attempt_target(&peer);
            drop(peer.app.handle_chat_ui(Action::Ready(
                attach,
                Ready(Arc::new(Mutex::new(Some(Ok(Arc::new(handle)))))),
            )));
        }
        if matches!(here, Here::Connecting) {
            let waiting = &mut peer.app.chat_ui;
            waiting
                .drafts
                .insert(peer.card, "Keep this unsent note".into());
            waiting
                .draft_attachments
                .insert(peer.card, vec![Attachment::file(FILE)]);
        } else {
            write(&mut peer.app, peer.card, "Keep this unsent note");
            let Some(CardRuntime::Chat(runtime)) = peer.app.cards.get_mut(&peer.card) else {
                unreachable!()
            };
            runtime.replace_attachments(vec![Attachment::file(FILE)]);
            let image =
                clipboard_image::Image::try_from((b"image".to_vec(), "image/png".to_owned()))
                    .unwrap();
            runtime
                .attachment_inserts
                .leave_unsent_for_test(image, PathBuf::from("/fixture/notes.txt"));
        }
        let unreceived = !matches!(here, Here::Connecting);

        let CardKind::Terminal(mut terminal) = crate::app::tests::terminal_card_state().kind else {
            unreachable!()
        };
        terminal.launch = open
            .launch
            .terminal_recipe()
            .expect("the chat has a terminal");
        let source = terminal.id;
        drop(project(
            &mut peer.app,
            peer.channel,
            peer.card,
            CardKind::Terminal(terminal),
        ));
        assert!(!matches!(
            peer.app.cards.get(&peer.card),
            Some(CardRuntime::Chat(_))
        ));
        let origin = peer
            .app
            .terminal_return_draft(source, Some(&open))
            .expect("the note is kept with its conversation");
        let notices = &peer.app.notices;
        let said = notices
            .recent()
            .map(|entry| &entry.notice.message)
            .find(|said| said.contains("switched to its terminal in another window"))
            .expect("the switch is reported");
        assert_eq!(said.contains("until this window closes"), unreceived);
        assert!(!peer.app.shared_chat_has_local_work(peer.card));

        let mut back = open.clone();
        back.id = TerminalId::new();
        back.proof = None;
        if !same {
            back.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        }
        drop(project(
            &mut peer.app,
            peer.channel,
            peer.card,
            CardKind::Chat(back.clone()),
        ));
        let attach = attempt_target(&peer);
        let handle = ClientHandle::fixture(
            back.clone(),
            Snapshot {
                session_id: back.launch.session_id.clone(),
                ready: true,
                ..Snapshot::default()
            },
        );
        drop(peer.app.handle_chat_ui(Action::Ready(
            attach,
            Ready(Arc::new(Mutex::new(Some(Ok(Arc::new(handle)))))),
        )));
        let runtime = super::tests::chat_runtime(&peer.app, peer.card);
        assert_eq!(runtime.session.id, back.id);
        if same {
            assert_eq!(runtime.composer.text(), "Keep this unsent note");
            assert_eq!(runtime.attachments, vec![Attachment::file(FILE)]);
            assert_eq!(runtime.attachment_inserts.unsent.is_some(), unreceived);
            assert!(!peer.app.durable.kept_chat_drafts.contains_key(&origin));
        } else {
            assert_eq!(runtime.composer.text(), "");
            assert!(runtime.attachments.is_empty());
            assert!(runtime.attachment_inserts.unsent.is_none());
            assert_eq!(
                peer.app.durable.kept_chat_drafts[&origin].text,
                "Keep this unsent note"
            );
            assert!(peer.app.kept_chat_entry(origin).is_some());
        }
    }
}

/// The other window's start failed or was cancelled while this one was still
/// attaching: it returns to the draft, and the late answer changes nothing.
#[test]
fn a_start_given_up_elsewhere_returns_an_attaching_window_to_the_draft() {
    let mut peer = peer();
    write(&mut peer.app, peer.card, "not sent yet");
    attach_started(&mut peer);
    let target = attempt_target(&peer);

    drop(project(
        &mut peer.app,
        peer.channel,
        peer.card,
        CardKind::Chat(peer.draft.clone()),
    ));

    let runtime = draft_runtime(&peer.app, peer.card);
    assert_eq!(runtime.session, peer.draft);
    assert_eq!(runtime.unsent_text(), "not sent yet");
    assert!(!peer.app.chat_start_pending(peer.card));

    drop(peer.app.handle_chat_ui(Action::Ready(
        target,
        Ready(Arc::new(Mutex::new(Some(Err(chat::StartFailure::retry(
            "the chat ended".to_string(),
        )))))),
    )));
    assert!(peer.app.chat_ui.retiring.is_empty());
    assert_eq!(draft_runtime(&peer.app, peer.card).session, peer.draft);
}

/// A window that finished attaching, with its own session update still
/// waiting for the host's answer.
fn attached_with_update_pending(peer: &mut Peer) -> (uuid::Uuid, Change) {
    write(&mut peer.app, peer.card, "not sent yet");
    attach_started(peer);
    let target = attempt_target(peer);
    let handle = super::tests::fixture_handle(&peer.app, peer.card, Some("provider-conversation"));
    drop(peer.app.update(Message::ChatUi(Action::Ready(
        target,
        Ready(Arc::new(Mutex::new(Some(Ok(handle))))),
    ))));
    assert!(!peer.app.chat_is_draft(peer.card));
    let (operation, _, change) = peer.app.shared_views.pending.first().unwrap().clone();
    (operation, change)
}

fn assert_back_on_the_draft(peer: &Peer) {
    let runtime = draft_runtime(&peer.app, peer.card);
    assert_eq!(runtime.session, peer.draft);
    assert_eq!(runtime.unsent_text(), "not sent yet");
    assert!(peer.app.chat_ui.retiring.is_empty());
}

/// The host took this window's update before the other window gave the start
/// up: the attachment is dropped, not retired.
#[test]
fn a_start_given_up_after_attaching_returns_the_window_to_the_draft() {
    let mut peer = peer();
    let (operation, _) = attached_with_update_pending(&mut peer);
    let kind = peer.app.card_state(peer.card).unwrap().kind.clone();
    drop(project(&mut peer.app, peer.channel, peer.card, kind));
    peer.app
        .acknowledge_view_edit(Scope::Channel(peer.channel), Some(operation));
    assert!(peer.app.shared_views.pending.is_empty());

    drop(project(
        &mut peer.app,
        peer.channel,
        peer.card,
        CardKind::Chat(peer.draft.clone()),
    ));

    assert_back_on_the_draft(&peer);
}

#[test]
fn a_returned_draft_recovers_its_model_and_effort_after_attaching() {
    for (allocates, shows_candidate, shared_choice, delivered) in [
        (false, false, None, false),
        (true, false, None, false),
        (true, true, None, false),
        (true, true, Some(("peer-model", "medium")), false),
        (true, true, None, true),
    ] {
        let mut peer = peer();
        // Older drafts saved their choice with the window, separately from
        // the shared session descriptor.
        peer.app.chat_ui.draft_models.insert(
            peer.card,
            ChatDraftModel {
                session: peer.draft.id,
                provider: Provider::Claude,
                model: Some("saved-model".into()),
                reasoning: Some("low".into()),
            },
        );
        drop(peer.app.open_chat_draft(peer.card, peer.draft.clone()));
        drop(peer.app.remember_chat_model(
            Provider::Claude,
            Some("other-model".into()),
            Some("high".into()),
        ));
        if allocates {
            let mut candidate = peer.draft.clone();
            candidate.id = TerminalId::new();
            peer.app.workspace_model.views[0]
                .chat_pane_successions
                .push(crate::workspace_model::views::ChatPaneSuccession {
                    pane: peer.card,
                    previous: peer.draft.id,
                    current: candidate.id,
                });
            if shows_candidate {
                drop(project(
                    &mut peer.app,
                    peer.channel,
                    peer.card,
                    CardKind::Chat(candidate.clone()),
                ));
                let runtime = draft_runtime(&peer.app, peer.card);
                assert_eq!(
                    runtime.snapshot.selected_model.as_deref(),
                    Some("other-model")
                );
                assert!(!runtime.draft_model_chosen);
            }
            peer.draft = candidate;
        }
        let (operation, _) = attached_with_update_pending(&mut peer);
        let attached = peer.app.card_state(peer.card).unwrap().kind.clone();
        drop(project(&mut peer.app, peer.channel, peer.card, attached));
        peer.app
            .acknowledge_view_edit(Scope::Channel(peer.channel), Some(operation));
        assert!(peer.app.shared_views.pending.is_empty());

        if delivered {
            // The next unstarted descriptor on this allocation is a new
            // conversation once its former first message is in history.
            super::show_chat_snapshot_for_test(
                &mut peer.app,
                peer.card,
                Snapshot {
                    session_id: Some("provider-conversation".into()),
                    items: vec![Arc::new(chat::Item {
                        started_at: None,
                        id: "first".into(),
                        role: chat::Role::User,
                        content: chat::ItemContent::Text {
                            text: "the peer's first message".into(),
                            thinking: false,
                            phase: Default::default(),
                        },
                        at: None,
                    })],
                    ..Snapshot::default()
                },
            );
        }

        let mut returned = peer.draft.clone();
        if let Some((model, effort)) = shared_choice {
            draft_choice::set(&mut returned, &(Some(model.into()), Some(effort.into())));
        }
        drop(project(
            &mut peer.app,
            peer.channel,
            peer.card,
            CardKind::Chat(returned),
        ));

        assert!(
            peer.app.chat_is_draft(peer.card),
            "the draft should return with allocates={allocates}, shows_candidate={shows_candidate}, shared_choice={shared_choice:?}"
        );
        let runtime = draft_runtime(&peer.app, peer.card);
        let fallback = if delivered {
            ("other-model", "high")
        } else {
            ("saved-model", "low")
        };
        let (model, effort) = shared_choice.unwrap_or(fallback);
        assert_eq!(runtime.snapshot.selected_model.as_deref(), Some(model));
        assert_eq!(runtime.snapshot.reasoning.as_deref(), Some(effort));
        assert_eq!(runtime.draft_model_chosen, !delivered);
        assert_eq!(runtime.unsent_text(), "not sent yet");
    }
}

/// The other window gave the start up first, so the host refuses this window's
/// update. The refusal must not leave it attached to the abandoned start.
#[test]
fn a_start_given_up_before_the_update_lands_returns_the_window_to_the_draft() {
    let mut peer = peer();
    let (operation, change) = attached_with_update_pending(&mut peer);
    let mut model = peer.app.workspace_model.clone();
    let view = model
        .views
        .iter_mut()
        .find(|view| view.scope == Scope::Channel(peer.channel))
        .unwrap();
    view.revision += 1;
    view.panes[0].kind = CardKind::Chat(peer.draft.clone());
    model.sequence += 1;

    drop(
        peer.app
            .apply_workspace_model_update(test_server::conflicted_view(
                Scope::Channel(peer.channel),
                operation,
                change,
                &model,
                "The workspace view changed",
            )),
    );

    assert_back_on_the_draft(&peer);
}

/// A connection that arrives after the other window gave the start up is
/// dropped: it neither replaces the draft nor retires anything.
#[test]
fn a_late_connection_after_a_start_given_up_elsewhere_changes_nothing() {
    let mut peer = peer();
    attach_started(&mut peer);
    let target = attempt_target(&peer);
    let handle = super::tests::fixture_handle(&peer.app, peer.card, Some("provider-conversation"));

    drop(project(
        &mut peer.app,
        peer.channel,
        peer.card,
        CardKind::Chat(peer.draft.clone()),
    ));
    drop(peer.app.update(Message::ChatUi(Action::Ready(
        target,
        Ready(Arc::new(Mutex::new(Some(Ok(handle))))),
    ))));

    assert_eq!(draft_runtime(&peer.app, peer.card).session, peer.draft);
    assert!(peer.app.chat_ui.retiring.is_empty());
}

/// An attachment that already failed is not left on the failure when the
/// window it was attaching to goes back to its draft.
#[test]
fn a_start_given_up_elsewhere_replaces_a_failed_attachment_with_the_draft() {
    let mut peer = peer();
    attach_started(&mut peer);
    let target = attempt_target(&peer);
    drop(peer.app.handle_chat_ui(Action::Ready(
        target,
        Ready(Arc::new(Mutex::new(Some(Err(chat::StartFailure::retry(
            "the daemon went away".to_string(),
        )))))),
    )));
    assert!(matches!(
        peer.app.cards.get(&peer.card),
        Some(CardRuntime::Chat(runtime)) if runtime.never_attached()
    ));

    drop(project(
        &mut peer.app,
        peer.channel,
        peer.card,
        CardKind::Chat(peer.draft.clone()),
    ));

    assert_eq!(draft_runtime(&peer.app, peer.card).session, peer.draft);
    assert!(peer.app.chat_ui.retiring.is_empty());
}

/// Only a card this window released follows the shared pane back. A window's
/// own attachment is not taken down by an unstarted descriptor of the same id.
#[test]
fn a_chat_this_window_did_not_release_ignores_a_returned_draft() {
    let mut peer = peer();
    assert!(
        !peer
            .app
            .release_chat_returned_to_draft(peer.card, &peer.draft)
    );
    attach_started(&mut peer);
    peer.app.forget_peer_started(peer.card);
    assert!(
        !peer
            .app
            .release_chat_returned_to_draft(peer.card, &peer.draft)
    );
    assert!(peer.app.chat_start_pending(peer.card));
}

#[test]
fn a_file_choice_holds_the_draft_until_it_ends_and_then_attaches() {
    let mut peer = peer();
    let ticket = {
        let Some(CardRuntime::Chat(runtime)) = peer.app.cards.get_mut(&peer.card) else {
            panic!("expected a chat runtime");
        };
        runtime.begin_attachment_choice().unwrap()
    };
    let accepted = started(&peer.draft);
    drop(project(
        &mut peer.app,
        peer.channel,
        peer.card,
        CardKind::Chat(accepted.clone()),
    ));
    assert!(peer.app.chat_is_draft(peer.card));

    drop(peer.app.handle_chat_ui(Action::Attached(ticket, Ok(None))));

    assert!(peer.app.chat_start_matches(peer.card, &accepted));
    assert!(peer.app.chat_ui.retiring.is_empty());
}

/// Any number of files chosen for a draft another window started are
/// staged for the conversation it attached to, with nothing to refuse.
#[test]
fn a_file_choice_ending_after_the_draft_attaches_elsewhere_is_not_refused() {
    let mut peer = peer();
    let ticket = {
        let Some(CardRuntime::Chat(runtime)) = peer.app.cards.get_mut(&peer.card) else {
            panic!("expected a chat runtime");
        };
        runtime.begin_attachment_choice().unwrap()
    };
    let accepted = started(&peer.draft);
    drop(project(
        &mut peer.app,
        peer.channel,
        peer.card,
        CardKind::Chat(accepted.clone()),
    ));
    let notes = super::tests::chosen_files(peer._directory.path(), 30);
    peer.app.status = None;

    drop(
        peer.app
            .handle_chat_ui(Action::Attached(ticket, Ok(Some(notes.clone())))),
    );

    assert!(peer.app.status.is_none(), "{:?}", peer.app.status);
    assert!(
        peer.app.chat_is_draft(peer.card),
        "staging the files holds the draft"
    );
    let (ticket, staged) = {
        let Some(CardRuntime::Chat(runtime)) = peer.app.cards.get_mut(&peer.card) else {
            panic!("expected a chat runtime");
        };
        let ticket = attachment_inserts::Work::from_pending(
            runtime
                .attachment_inserts
                .admission
                .pending_files()
                .expect("the files are staged"),
        );
        (
            ticket,
            notes.iter().map(Attachment::file).collect::<Vec<_>>(),
        )
    };
    drop(
        peer.app
            .handle_chat_ui(Action::AttachmentsPrepared(ticket, Ok(staged.clone()))),
    );

    assert!(peer.app.chat_start_matches(peer.card, &accepted));
    assert!(peer.app.status.is_none(), "{:?}", peer.app.status);
    assert_eq!(peer.app.chat_ui.draft_attachments[&peer.card], staged);
}

#[test]
fn a_paste_holds_the_draft_until_it_ends_and_then_attaches() {
    let mut peer = peer();
    let ticket = {
        let Some(CardRuntime::Chat(runtime)) = peer.app.cards.get_mut(&peer.card) else {
            panic!("expected a chat runtime");
        };
        runtime.begin_text_paste()
    };
    let accepted = started(&peer.draft);
    drop(project(
        &mut peer.app,
        peer.channel,
        peer.card,
        CardKind::Chat(accepted.clone()),
    ));
    assert!(peer.app.chat_is_draft(peer.card));

    drop(
        peer.app
            .handle_chat_ui(Action::PastedText(ticket, Ok(Some("pasted".to_string())))),
    );

    assert!(peer.app.chat_start_matches(peer.card, &accepted));
    assert!(
        peer.app
            .chat_ui
            .drafts
            .get(&peer.card)
            .is_some_and(|text| text.contains("pasted")),
        "the finished paste goes with the rest of the draft"
    );
}

/// A window whose own save lost the race has no pending start any more, and
/// its Send would otherwise do nothing until the next model update. What it
/// tried to send is still its writing.
#[test]
fn losing_a_start_to_another_window_attaches_once_the_save_has_answered() {
    let mut peer = peer();
    write(&mut peer.app, peer.card, "my own first message");
    let target = draft_runtime(&peer.app, peer.card).target;
    peer.app
        .chat_ui
        .phases
        .insert(peer.card, Phase::SavingDraft { target });
    let accepted = started(&peer.draft);
    drop(project(
        &mut peer.app,
        peer.channel,
        peer.card,
        CardKind::Chat(accepted.clone()),
    ));
    assert!(
        peer.app.chat_is_draft(peer.card),
        "a save under way keeps its draft"
    );

    peer.app.chat_ui.phases.remove(&peer.card);
    drop(peer.app.adopt_stored_draft_session(peer.card));

    assert!(peer.app.chat_start_matches(peer.card, &accepted));
    assert_eq!(
        peer.app.chat_ui.drafts.get(&peer.card).map(String::as_str),
        Some("my own first message")
    );
}

fn session_update(peer: &mut Peer, publish: chat::Session, current: chat::Session) -> uuid::Uuid {
    session_update_under_title(peer, publish, current, "Shared")
}

fn session_update_under_title(
    peer: &mut Peer,
    publish: chat::Session,
    current: chat::Session,
    current_title: &str,
) -> uuid::Uuid {
    let pane = |kind| Pane {
        id: peer.card,
        title: "Shared".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 1.0,
        scope: None,
        kind,
    };
    let change = Change::Update {
        before: pane(CardKind::Chat(peer.draft.clone())),
        pane: pane(CardKind::Chat(publish)),
    };
    let operation = uuid::Uuid::new_v4();
    let scope = Scope::Channel(peer.channel);
    peer.app
        .shared_views
        .pending
        .push((operation, scope.clone(), change.clone()));
    let mut model = peer.app.workspace_model.clone();
    let view = model
        .views
        .iter_mut()
        .find(|view| view.scope == scope)
        .unwrap();
    view.revision += 1;
    let matches_session = matches!(&change, Change::Update { pane, .. }
        if pane.kind == CardKind::Chat(current.clone()));
    view.panes = vec![Pane {
        title: current_title.into(),
        ..pane(CardKind::Chat(current))
    }];
    model.sequence += 1;
    let update = test_server::conflicted_view(
        scope,
        operation,
        change,
        &model,
        "The workspace view changed",
    );
    if matches_session {
        assert!(matches!(update, ModelUpdate::Committed { .. }));
    } else {
        assert!(matches!(update, ModelUpdate::ScopeConflicted { .. }));
    }
    drop(peer.app.apply_workspace_model_update(update));
    operation
}

fn warned_of_refused_update(peer: &Peer) -> bool {
    peer.app
        .notices
        .recent()
        .any(|entry| entry.notice.message.contains("changed elsewhere"))
}

/// Two windows attached to one conversation learn its provider session at the
/// same time. The one that publishes second has lost nothing.
#[test]
fn losing_a_race_to_the_same_session_update_is_not_worth_a_warning() {
    let mut peer = peer();
    let accepted = started(&peer.draft);
    let operation = session_update(&mut peer, accepted.clone(), accepted);

    assert!(!warned_of_refused_update(&peer));
    assert!(
        !peer
            .app
            .shared_views
            .pending
            .iter()
            .any(|(id, _, _)| *id == operation)
    );
}

#[test]
fn losing_a_race_to_a_different_session_update_still_warns() {
    let mut peer = peer();
    let accepted = started(&peer.draft);
    let mut other = accepted.clone();
    other.launch.session_id = Some("another-provider-conversation".into());

    session_update(&mut peer, accepted, other);

    assert!(warned_of_refused_update(&peer));
}

/// What this window wrote reaches the composer of the conversation it attaches
/// to, not only the stash it waits in.
#[test]
fn what_this_window_wrote_is_in_the_composer_once_attached() {
    let mut peer = peer();
    write(&mut peer.app, peer.card, "not sent yet");
    attach_started(&mut peer);
    let target = attempt_target(&peer);

    let handle = super::tests::fixture_handle(&peer.app, peer.card, Some("provider-conversation"));
    drop(peer.app.update(Message::ChatUi(Action::Ready(
        target,
        Ready(Arc::new(Mutex::new(Some(Ok(handle))))),
    ))));

    let Some(CardRuntime::Chat(runtime)) = peer.app.cards.get(&peer.card) else {
        panic!("expected the attached conversation");
    };
    assert!(!runtime.is_draft());
    assert_eq!(runtime.unsent_text(), "not sent yet");
    assert!(!peer.app.chat_ui.drafts.contains_key(&peer.card));
}

/// The first send names the conversation while each window's session update is
/// on its way. The update never changed the name, so losing it loses nothing.
#[test]
fn losing_a_race_after_the_conversation_was_named_stays_quiet() {
    let mut peer = peer();
    let accepted = started(&peer.draft);

    session_update_under_title(
        &mut peer,
        accepted.clone(),
        accepted,
        "Summarize the release checklist",
    );

    assert!(!warned_of_refused_update(&peer));
}

/// A refused edit that changed no session can be a lost name or width, so it
/// is not mistaken for a session update another window already made.
#[test]
fn a_refusal_with_no_session_change_still_warns() {
    let mut peer = peer();
    let scope = Scope::Channel(peer.channel);
    let pane = peer
        .app
        .workspace_model
        .views
        .iter()
        .find(|view| view.scope == scope)
        .unwrap()
        .panes[0]
        .clone();
    let change = Change::Update {
        before: pane.clone(),
        pane,
    };
    let operation = uuid::Uuid::new_v4();
    peer.app
        .shared_views
        .pending
        .push((operation, scope.clone(), change.clone()));

    // Exercise the reducer's defensive classification. The publisher retries
    // a revision conflict when the edit itself changes no source.
    drop(peer.app.refuse_conflicting_view_change(
        scope,
        operation,
        change,
        "The workspace view changed".into(),
    ));
    assert!(warned_of_refused_update(&peer));
}

/// A window that attached to a chat another window is running.
fn working_chat(peer: &mut Peer) -> uuid::Uuid {
    let (operation, _) = attached_with_update_pending(peer);
    publish_activity(peer, |snapshot| snapshot.busy = true);
    operation
}

/// What the provider reports reaches the handle whether or not the pane is on
/// screen. The runtime's own copy is left alone, as it is for a hidden pane.
fn publish_activity(peer: &Peer, change: impl FnOnce(&mut Snapshot)) {
    let Some(CardRuntime::Chat(runtime)) = peer.app.cards.get(&peer.card) else {
        panic!("expected a chat runtime");
    };
    let handle = runtime.handle().unwrap();
    let mut snapshot = (*handle.snapshot()).clone();
    change(&mut snapshot);
    handle.publish_snapshot_for_test(snapshot);
}

fn card_open(peer: &Peer) -> bool {
    peer.app
        .card_state(peer.card)
        .is_some_and(|state| state.existence.is_open())
        && peer.app.workspace.pending_close().is_none()
        && !peer.app.chat_close_owned(peer.card)
}

/// Closing a pane ends it for every window, so one that is working asks first,
/// and keeping it changes nothing.
#[test]
fn closing_a_working_chat_asks_and_keeping_it_changes_nothing() {
    let mut peer = peer();
    working_chat(&mut peer);

    drop(peer.app.update(Message::EndCard(peer.card)));
    assert!(peer.app.chat_close_dialog_visible());
    assert!(card_open(&peer));

    drop(peer.app.update(Message::CancelChatClose));
    assert!(!peer.app.chat_close_dialog_visible());
    assert!(card_open(&peer));
}

#[test]
fn stopping_a_working_chat_closes_it_once_confirmed() {
    let mut peer = peer();
    working_chat(&mut peer);
    drop(peer.app.update(Message::EndCard(peer.card)));
    assert!(peer.app.chat_close_dialog_visible());

    drop(peer.app.update(Message::ConfirmChatClose));

    assert!(!peer.app.chat_close_dialog_visible());
    assert!(!card_open(&peer));
}

/// The window may still be attaching, in which case it cannot know the chat is
/// idle.
#[test]
fn closing_a_chat_this_window_is_attaching_to_asks() {
    let mut peer = peer();
    attach_started(&mut peer);

    drop(peer.app.update(Message::EndCard(peer.card)));

    assert!(peer.app.chat_close_dialog_visible());
    assert!(card_open(&peer));
}

#[test]
fn a_close_with_nothing_working_does_not_ask() {
    let mut draft = peer();
    drop(draft.app.update(Message::EndCard(draft.card)));
    assert!(!draft.app.chat_close_dialog_visible());

    let mut idle = peer();
    attached_with_update_pending(&mut idle);
    drop(idle.app.update(Message::EndCard(idle.card)));
    assert!(!idle.app.chat_close_dialog_visible());
}

/// Delegated work outlives the turn that started it, and closing stops it too.
#[test]
fn closing_a_chat_with_a_running_background_agent_asks() {
    let mut peer = peer();
    attached_with_update_pending(&mut peer);
    publish_activity(&peer, |snapshot| {
        snapshot.subagents.push(chat::Subagent {
            id: "agent".into(),
            kind: "general".into(),
            description: "Background work".into(),
            status: chat::ToolStatus::Running,
            model: None,
            waiting: false,
            detail: String::new(),
            background: true,
            items: Vec::new(),
        });
    });

    drop(peer.app.update(Message::EndCard(peer.card)));

    assert!(peer.app.chat_close_dialog_visible());
}

/// The copy on the runtime is only refreshed on screen, so a turn that ended
/// while the pane was hidden still looks busy there.
#[test]
fn a_chat_that_finished_while_hidden_closes_without_asking() {
    let mut peer = peer();
    attached_with_update_pending(&mut peer);
    let CardRuntime::Chat(runtime) = peer.app.cards.get_mut(&peer.card).unwrap() else {
        panic!("expected a chat runtime");
    };
    Arc::make_mut(&mut runtime.snapshot).busy = true;

    drop(peer.app.update(Message::EndCard(peer.card)));

    assert!(!peer.app.chat_close_dialog_visible());
}

/// Closing while the first message is on its way would drop the prompt, at
/// every step of the send: saving it, starting the provider, and waiting for
/// the provider to come up, which the provider reports as doing nothing.
#[test]
fn closing_at_any_step_of_this_windows_first_send_asks_and_keeps_the_message() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = super::tests::draft_chat_for_provider(&mut app, Provider::Claude);
    write(&mut app, card, "hello");

    super::tests::submit(&mut app, card);
    assert!(app.chat_start_pending(card), "the provider is starting");
    let asks_and_keeps = |app: &mut Cagents| {
        drop(app.update(Message::EndCard(card)));
        assert!(app.chat_close_dialog_visible());
        drop(app.update(Message::CancelChatClose));
        assert!(!app.chat_close_dialog_visible());
        let Some(CardRuntime::Chat(runtime)) = app.cards.get(&card) else {
            panic!("the chat stays");
        };
        assert!(runtime.queued.is_some(), "and so does its first message");
    };
    asks_and_keeps(&mut app);

    let target = super::tests::chat_runtime_attempt(&app, card);
    let handle = super::tests::fixture_handle(&app, card, None);
    handle.replace_snapshot_for_test(Snapshot {
        ready: false,
        ..Snapshot::default()
    });
    super::tests::answer_start(&mut app, target, Ok(handle));
    assert!(!app.chat_start_pending(card), "attached, not yet up");
    asks_and_keeps(&mut app);
    let session = app.chat_working_session(card).unwrap();
    assert!(session.1, "this window knows what it sent");
}

/// A window that came to the conversation from elsewhere has no message of its
/// own to go by; a provider still coming up reports idle and has not been.
#[test]
fn closing_a_conversation_still_coming_up_elsewhere_asks_without_claiming_it_works() {
    let mut peer = peer();
    attached_with_update_pending(&mut peer);
    publish_activity(&peer, |snapshot| snapshot.ready = false);

    assert!(!peer.app.chat_working_session(peer.card).unwrap().1);
    drop(peer.app.update(Message::EndCard(peer.card)));
    assert!(peer.app.chat_close_dialog_visible());

    drop(peer.app.update(Message::CancelChatClose));
    assert!(card_open(&peer));
}

/// Closes held behind a question go on once its conversation is gone, and a
/// second close of any kind waits rather than opening a dialog under it.
#[test]
fn closes_waiting_on_a_question_go_on_when_it_ends_elsewhere() {
    let mut peer = peer();
    let operation = working_chat(&mut peer);
    let kind = peer.app.card_state(peer.card).unwrap().kind.clone();
    drop(project(&mut peer.app, peer.channel, peer.card, kind));
    peer.app
        .acknowledge_view_edit(Scope::Channel(peer.channel), Some(operation));
    drop(peer.app.update(Message::EndCard(peer.card)));

    let waiting = CardId::new();
    drop(peer.app.begin_card_close(waiting));
    assert!(peer.app.terminal_close_state.intent.is_none());
    assert!(peer.app.pane_close_owned(waiting));

    let replacement = draft_session(peer._directory.path());
    drop(project(
        &mut peer.app,
        peer.channel,
        peer.card,
        CardKind::Chat(replacement),
    ));
    drop(peer.app.update(Message::CancelChatClose));

    assert!(peer.app.terminal_close_state.queued.is_empty());
    assert!(!peer.app.pane_close_owned(waiting));
}

/// An answer that arrives just as its question ends must not answer the next
/// question, which the reader has not seen.
#[test]
fn an_answer_to_a_question_that_ended_does_not_answer_the_next() {
    for answer in [
        Message::ConfirmChatClose,
        Message::EscapeDialog,
        Message::CancelDialog,
    ] {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let mut working = |thread| super::tests::working_chat(&mut app, thread);
        let asked = working("asked-thread");
        let next = working("next-thread");

        drop(app.update(Message::EndCard(asked)));
        assert!(app.chat_close_asked(asked));
        drop(app.begin_card_close(next));
        assert_eq!(app.terminal_close_state.queued.len(), 1);
        let Some(CardKind::Chat(session)) = app.card_state(asked).map(|state| state.kind.clone())
        else {
            panic!("expected a chat");
        };
        app.replace_chat_conversation(
            asked,
            chat::Session {
                id: TerminalId::new(),
                ..session
            },
        );

        drop(app.update(answer));

        assert!(app.chat_close_asked(next));
        assert!(!app.chat_close_owned(next));
        assert!(
            app.card_state(next)
                .is_some_and(|state| state.existence.is_open())
        );
    }
}

/// A window attached to a conversation another window is starting holds its
/// message rather than sending it to a provider that would refuse it.
#[test]
fn a_message_written_while_the_provider_comes_up_waits_in_the_composer() {
    let mut peer = peer();
    attached_with_update_pending(&mut peer);
    let target = {
        let Some(CardRuntime::Chat(runtime)) = peer.app.cards.get_mut(&peer.card) else {
            panic!("expected a chat runtime");
        };
        Arc::make_mut(&mut runtime.snapshot).ready = false;
        runtime.replace_draft(text_editor::Content::with_text("from this window"));
        runtime.target
    };

    drop(
        peer.app
            .update(Message::ChatUi(Action::Submit(target, PromptMode::Send))),
    );

    let Some(CardRuntime::Chat(runtime)) = peer.app.cards.get(&peer.card) else {
        panic!("expected a chat runtime");
    };
    assert!(runtime.commands.is_idle());
    assert!(runtime.error.is_none());
    assert_eq!(runtime.unsent_text(), "from this window");
}

/// A provider coming up and in error is not going to work on anything.
#[test]
fn a_provider_that_failed_coming_up_closes_without_asking() {
    let mut peer = peer();
    attached_with_update_pending(&mut peer);
    publish_activity(&peer, |snapshot| {
        snapshot.ready = false;
        snapshot.error = Some("the provider could not start".into());
    });

    assert!(peer.app.chat_working_session(peer.card).is_none());
}

/// A popup that closes under the question hands it the reader's keyboard state.
#[test]
fn answering_restores_the_keyboard_state_a_popup_handed_over() {
    let mut peer = peer();
    working_chat(&mut peer);
    peer.app.core.set_keyboard_nav(false);
    drop(peer.app.update(Message::EndCard(peer.card)));

    assert!(peer.app.adopt_chat_close_keyboard_nav(true));
    drop(peer.app.update(Message::CancelChatClose));

    assert!(peer.app.core.keyboard_nav());
}

/// A question about a conversation that has since been closed or replaced has
/// no answer left, and must not hold the window's keyboard behind it.
#[test]
fn the_question_ends_when_the_other_window_replaces_the_conversation() {
    let mut peer = peer();
    let operation = working_chat(&mut peer);
    let kind = peer.app.card_state(peer.card).unwrap().kind.clone();
    drop(project(&mut peer.app, peer.channel, peer.card, kind));
    peer.app
        .acknowledge_view_edit(Scope::Channel(peer.channel), Some(operation));
    drop(peer.app.update(Message::EndCard(peer.card)));
    assert!(peer.app.chat_close_dialog_visible());

    let replacement = draft_session(peer._directory.path());
    drop(project(
        &mut peer.app,
        peer.channel,
        peer.card,
        CardKind::Chat(replacement),
    ));

    assert!(!peer.app.chat_close_dialog_visible());

    // An answer already on its way cannot close what replaced the conversation.
    drop(peer.app.update(Message::ConfirmChatClose));
    assert!(!peer.app.chat_close_asked(peer.card));
    assert!(card_open(&peer));
}

/// A question asked beside a close under way could end up under that close's
/// own dialog, so it waits for it. With nothing to ask, the chat needn't wait.
#[test]
fn a_working_chat_asks_only_after_the_close_ahead_of_it() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let mut chat = |thread, busy| {
        let card = super::tests::live_chat_for_provider(&mut app, Provider::Claude, Some(thread));
        let Some(CardRuntime::Chat(runtime)) = app.cards.get(&card) else {
            panic!("expected a chat runtime");
        };
        let handle = runtime.handle().unwrap();
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.ready = true;
        snapshot.busy = busy;
        handle.publish_snapshot_for_test(snapshot);
        card
    };
    let ahead = chat("ahead-thread", false);
    let working = chat("working-thread", true);
    let idle = chat("idle-thread", false);
    app.chrome_ui.closing_group.push(ahead);

    drop(app.update(Message::EndCard(working)));
    assert!(!app.chat_close_dialog_visible());
    assert!(app.pane_close_owned(working));
    assert_eq!(app.terminal_close_state.queued.len(), 1);

    drop(app.update(Message::EndCard(idle)));
    assert_eq!(app.terminal_close_state.queued.len(), 1);
    assert!(!app.chat_close_asked(idle));

    app.chrome_ui.closing_group.clear();
    drop(app.next_queued_card_close());
    assert!(app.chat_close_asked(working));
    assert!(!app.chat_close_owned(working));
}

/// History means this chat has lost its provider rather than yet to get one.
/// Holding the message there would be a dead composer with no explanation.
#[test]
fn a_chat_with_history_that_lost_its_provider_does_not_hold_a_message() {
    let mut peer = peer();
    attached_with_update_pending(&mut peer);
    let Some(CardRuntime::Chat(runtime)) = peer.app.cards.get_mut(&peer.card) else {
        panic!("expected a chat runtime");
    };
    Arc::make_mut(&mut runtime.snapshot).ready = false;
    assert!(runtime.provider_coming_up());

    Arc::make_mut(&mut runtime.snapshot).items = vec![
        chat::Item {
            id: "earlier".into(),
            role: chat::Role::Assistant,
            content: chat::ItemContent::Text {
                text: "An earlier reply".into(),
                thinking: false,
                phase: chat::Phase::Final,
            },
            started_at: None,
            at: None,
        }
        .into(),
    ];

    assert!(!runtime.provider_coming_up());
}

/// Esc goes through update like the dialog's buttons, so the close waiting
/// behind the question gets its turn straight away, whether the question drawn
/// answers it or the window does before the question's first frame.
#[test]
fn escape_on_the_question_lets_the_next_close_ask() {
    for drawn in [false, true] {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let mut working = |thread| {
            let card =
                super::tests::live_chat_for_provider(&mut app, Provider::Claude, Some(thread));
            let Some(CardRuntime::Chat(runtime)) = app.cards.get(&card) else {
                panic!("expected a chat runtime");
            };
            let handle = runtime.handle().unwrap();
            let mut snapshot = (*handle.snapshot()).clone();
            snapshot.busy = true;
            handle.publish_snapshot_for_test(snapshot);
            card
        };
        let asked = working("asked-thread");
        let next = working("next-thread");
        drop(app.update(Message::EndCard(asked)));
        drop(app.begin_card_close(next));
        assert!(app.chat_close_asked(asked));

        // Escape answers the question within its own update.
        let event = crate::app::dialog_ui::tests::key_press(iced::keyboard::key::Named::Escape);
        if drawn {
            let confirm = widget::Id::new("dialog.chat-close.confirm");
            drop(crate::app::dialog_ui::tests::press(
                &mut app, confirm, event,
            ));
        } else {
            drop(app.update(Message::KeyEvent {
                event,
                captured: false,
            }));
        }

        assert!(app.chat_close_asked(next), "drawn={drawn}");
        assert!(!app.chat_close_owned(asked), "drawn={drawn}");
    }
}

/// A chat that would ask before closing, closed behind another pane's close,
/// says what it waits for, and asks once that close has settled.
#[test]
fn a_working_chat_closed_behind_another_pane_says_what_it_waits_for() {
    let mut app = crate::app::tests::context_inspector_test_app(true);
    let closing = app.workspace.focused().unwrap();
    let title = app.card_state(closing).unwrap().title.clone();
    let chat = super::tests::live_chat_for_provider(&mut app, Provider::Claude, Some("working"));
    let Some(CardRuntime::Chat(runtime)) = app.cards.get(&chat) else {
        panic!("expected a chat runtime");
    };
    let handle = runtime.handle().unwrap();
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.busy = true;
    handle.publish_snapshot_for_test(snapshot);
    let waiting = |app: &Cagents| {
        app.status
            .iter()
            .chain(app.notices.recent().map(|entry| &entry.notice))
            .find(|notice| notice.key == Some(NoticeKey::CloseWaiting(chat)))
            .map(|notice| notice.message.clone())
    };

    app.terminal_close_state.completed_release = Some(closing);
    drop(app.update(Message::EndCard(chat)));
    assert!(!app.chat_close_asked(chat));
    let said = waiting(&app).expect("the wait is reported");
    assert!(said.contains(&title), "{said}");

    app.terminal_close_state.completed_release = None;
    drop(app.next_queued_card_close());
    assert!(app.chat_close_asked(chat));
    assert_eq!(waiting(&app), None);
}

/// A chat waiting behind a removal nothing will finish can be closed again, as
/// its notice says, and then asks its question.
#[test]
fn a_working_chat_closed_again_stops_waiting_for_a_stranded_removal() {
    let mut app = crate::app::tests::context_inspector_test_app(true);
    let stranded = app.workspace.focused().unwrap();
    let chat = super::tests::live_chat_for_provider(&mut app, Provider::Claude, Some("working"));
    let Some(CardRuntime::Chat(runtime)) = app.cards.get(&chat) else {
        panic!("expected a chat runtime");
    };
    let handle = runtime.handle().unwrap();
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.busy = true;
    handle.publish_snapshot_for_test(snapshot);

    app.workspace.request_close(stranded).unwrap();
    drop(app.update(Message::EndCard(chat)));
    assert!(!app.chat_close_asked(chat));
    assert!(app.close_control_enabled(chat));
    let said = |app: &Cagents| {
        app.status
            .iter()
            .chain(app.notices.recent().map(|entry| &entry.notice))
            .find(|notice| notice.key == Some(NoticeKey::CloseWaiting(chat)))
            .map(|notice| notice.message.clone())
    };
    let notice = said(&app).expect("the wait is reported");
    assert!(notice.contains("again to close it now"), "{notice}");

    drop(app.update(Message::EndCard(chat)));
    assert!(app.chat_close_asked(chat));
    assert!(app.terminal_close_state.queued.is_empty());
    assert_eq!(said(&app), None);
    assert!(app.card_state(stranded).unwrap().existence.is_open());
}

/// A close its views held up joins the others' queue when it goes on, so the
/// way past a removal nothing will finish is open to it too.
#[test]
fn a_held_up_close_can_pass_a_stranded_removal() {
    let mut app = crate::app::tests::context_inspector_test_app(true);
    let stranded = app.workspace.focused().unwrap();
    let chat = super::tests::live_chat_for_provider(&mut app, Provider::Claude, Some("working"));
    let Some(CardRuntime::Chat(runtime)) = app.cards.get(&chat) else {
        panic!("expected a chat runtime");
    };
    let handle = runtime.handle().unwrap();
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.busy = true;
    handle.publish_snapshot_for_test(snapshot);

    app.workspace.request_close(stranded).unwrap();
    drop(app.close_chat_again_later(chat, false));
    assert!(!app.close_control_enabled(chat));
    drop(app.update(Message::CloseChatAgain(chat, 1)));
    assert!(app.terminal_close_state.held_chats.is_empty());
    assert!(app.close_control_enabled(chat));

    drop(app.update(Message::EndCard(chat)));
    assert!(app.chat_close_asked(chat));
    assert!(app.card_state(stranded).unwrap().existence.is_open());
}

/// Keep open is the last word, whatever close was held before it.
#[test]
fn keeping_a_chat_open_ends_a_close_held_before() {
    let mut app = crate::app::tests::context_inspector_test_app(true);
    let chat = super::tests::live_chat_for_provider(&mut app, Provider::Claude, Some("working"));
    let Some(CardRuntime::Chat(runtime)) = app.cards.get(&chat) else {
        panic!("expected a chat runtime");
    };
    let handle = runtime.handle().unwrap();
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.busy = true;
    handle.publish_snapshot_for_test(snapshot);

    drop(app.close_chat_again_later(chat, true));
    drop(app.continue_chat_close(chat));
    assert!(app.chat_close_asked(chat));
    drop(app.cancel_chat_close());
    drop(app.update(Message::CloseChatAgain(chat, 1)));
    assert!(!app.chat_close_asked(chat));
    assert!(app.card_state(chat).unwrap().existence.is_open());
    assert!(app.terminal_close_state.held_chats.is_empty());
}

/// Gives `peer` a store of its own holding the draft it shows, as each
/// window's own sessions database does.
fn with_own_store(peer: &mut Peer) -> Arc<crate::persistence::StateStore> {
    let (writer, _) = crate::session::SessionRuntime::open(
        peer._directory.path().join("window-b.sqlite3"),
        crate::model::BootId::new("peer-own-store"),
    )
    .unwrap();
    writer.snapshot(peer.app.persistent_workspace());
    writer.flush(std::time::Duration::from_secs(5)).unwrap();
    let store = writer.operation_store();
    peer.app.session = Some(writer);
    store
}

/// Saves what `peer` shows and returns the chat its own store then holds.
fn saved_chat(
    peer: &Cagents,
    card: CardId,
    store: &crate::persistence::StateStore,
) -> chat::Session {
    let writer = peer.session.as_ref().unwrap();
    writer
        .flush(std::time::Duration::from_secs(5))
        .unwrap_or_else(|error| panic!("this window's store refused the pane: {error}"));
    assert_eq!(writer.last_error(), None);
    match store.load_card(card, None).unwrap().map(|card| card.kind) {
        Some(CardKind::Chat(session)) => session,
        other => panic!("expected a saved chat, found {other:?}"),
    }
}

fn retained_claude(session: &chat::Session) -> chat::Session {
    let mut retained = session.clone();
    retained.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    retained.native_continuity = chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
    retained.proof = Some(crate::model::HostSessionProof {
        host_session_id: "fixture-host".into(),
        boot_id: "fixture-boot".into(),
        host_incarnation: "fixture-incarnation".into(),
    });
    assert!(retained.has_valid_native_continuity());
    retained
}

/// The other window's Send saves the draft under a new identity, which its
/// own store records. This window only follows the shared view, and its own
/// store would refuse every later write of the pane unless it takes that
/// conversation too (#2176). So would a resume in the other window, which
/// starts a successor conversation (#2402), and a start given up there, which
/// returns the same conversation to a draft that no longer retains its
/// provider (#2349).
#[test]
fn this_windows_store_follows_the_conversation_another_window_moves_the_pane_to() {
    let mut peer = peer();
    let store = with_own_store(&mut peer);
    let mut candidate = peer.draft.clone();
    candidate.id = TerminalId::new();
    let accepted = retained_claude(&candidate);

    for (step, kind) in [
        ("first send", candidate.clone()),
        ("started", accepted.clone()),
        ("returned to the draft", candidate.clone()),
        ("started again", accepted.clone()),
        ("resumed", {
            let mut successor = retained_claude(&accepted);
            successor.id = TerminalId::new();
            successor
        }),
    ] {
        drop(project(
            &mut peer.app,
            peer.channel,
            peer.card,
            CardKind::Chat(kind.clone()),
        ));
        assert_eq!(saved_chat(&peer.app, peer.card, &store), kind, "{step}");
    }
}

/// Both windows send the shared draft's first message at once. This window's
/// own send has queued its conversation for its store, which holds it once
/// written, when the other window's start wins the shared view. The store
/// follows the winner whether or not its own write landed first, rather than
/// refusing every later write of the pane.
#[test]
fn this_windows_store_follows_the_other_windows_start_while_its_own_send_saves() {
    for own_send_written in [false, true] {
        let mut peer = peer();
        let store = with_own_store(&mut peer);
        write(&mut peer.app, peer.card, "my own first message");
        let target = draft_runtime(&peer.app, peer.card).target;
        drop(peer.app.start_chat_draft(target));
        let own = peer
            .app
            .draft_start_candidate(peer.card)
            .expect("this window's send is saving")
            .clone();
        if own_send_written {
            assert_eq!(saved_chat(&peer.app, peer.card, &store), own);
        }

        let mut theirs = peer.draft.clone();
        theirs.id = TerminalId::new();
        let theirs = retained_claude(&theirs);
        drop(project(
            &mut peer.app,
            peer.channel,
            peer.card,
            CardKind::Chat(theirs.clone()),
        ));
        assert_eq!(
            saved_chat(&peer.app, peer.card, &store),
            theirs,
            "own send written first: {own_send_written}"
        );
    }
}

/// Unsent text in this window that only repeats the message the other window
/// sent goes once the transcript shows that message; anything else stays.
#[test]
fn a_copy_of_the_first_message_leaves_the_composer_and_other_writing_stays() {
    const SENT: &str = "Message from window A";
    for (text, kept) in [
        (SENT, ""),
        ("  Message from window A\n", ""),
        ("Notes typed in window B", "Notes typed in window B"),
    ] {
        let mut peer = peer();
        write(&mut peer.app, peer.card, text);
        let mut candidate = peer.draft.clone();
        candidate.id = TerminalId::new();
        drop(project(
            &mut peer.app,
            peer.channel,
            peer.card,
            CardKind::Chat(started(&candidate)),
        ));
        let target = attempt_target(&peer);
        let handle =
            super::tests::fixture_handle(&peer.app, peer.card, Some("provider-conversation"));
        drop(peer.app.update(Message::ChatUi(Action::Ready(
            target,
            Ready(Arc::new(Mutex::new(Some(Ok(handle))))),
        ))));
        let unsent = |peer: &Peer| match peer.app.cards.get(&peer.card) {
            Some(CardRuntime::Chat(runtime)) if !runtime.is_draft() => runtime.unsent_text(),
            _ => panic!("expected the attached conversation"),
        };
        assert_eq!(
            unsent(&peer),
            text,
            "{text:?}: kept until the transcript shows"
        );

        super::show_chat_snapshot_for_test(
            &mut peer.app,
            peer.card,
            Snapshot {
                session_id: Some("provider-conversation".into()),
                items: vec![Arc::new(chat::Item {
                    started_at: None,
                    id: "first".into(),
                    role: chat::Role::User,
                    content: chat::ItemContent::Text {
                        text: SENT.into(),
                        thinking: false,
                        phase: Default::default(),
                    },
                    at: None,
                })],
                ..Snapshot::default()
            },
        );
        assert_eq!(unsent(&peer), kept, "{text:?}");
    }
}

/// A file choice under way when the other window's first send arrives under
/// a new identity keeps the draft until it ends, and the chosen file comes
/// along to the attached conversation.
#[test]
fn a_file_chosen_while_another_window_sends_comes_along() {
    let _admission = super::attachment_draft::test_admission();
    const FILE: &str = "/repo/notes.txt";
    let mut peer = peer();
    write(&mut peer.app, peer.card, "notes");
    let ticket = {
        let Some(CardRuntime::Chat(runtime)) = peer.app.cards.get_mut(&peer.card) else {
            panic!("expected a chat runtime");
        };
        runtime.begin_attachment_choice().unwrap()
    };
    let mut candidate = peer.draft.clone();
    candidate.id = TerminalId::new();
    let accepted = started(&candidate);
    drop(project(
        &mut peer.app,
        peer.channel,
        peer.card,
        CardKind::Chat(accepted.clone()),
    ));
    assert!(
        peer.app.chat_is_draft(peer.card),
        "the chooser holds the draft"
    );

    drop(peer.app.handle_chat_ui(Action::Attached(
        ticket,
        Ok(Some(vec![std::path::PathBuf::from(FILE)])),
    )));
    assert!(
        peer.app.chat_is_draft(peer.card),
        "the file is still loading"
    );
    let ticket = attachment_inserts::Work::from_pending(
        draft_runtime(&peer.app, peer.card)
            .attachment_inserts
            .admission
            .pending_files()
            .unwrap(),
    );
    drop(peer.app.handle_chat_ui(Action::AttachmentsPrepared(
        ticket,
        Ok(vec![Attachment::file(FILE)]),
    )));
    assert!(peer.app.chat_start_matches(peer.card, &accepted));
    assert!(peer.app.chat_ui.retiring.is_empty());

    let handle = super::tests::fixture_handle(&peer.app, peer.card, Some("provider-conversation"));
    drop(peer.app.update(Message::ChatUi(Action::Ready(
        attempt_target(&peer),
        Ready(Arc::new(Mutex::new(Some(Ok(handle))))),
    ))));
    let Some(CardRuntime::Chat(runtime)) = peer.app.cards.get(&peer.card) else {
        panic!("expected the attached conversation");
    };
    assert!(!runtime.is_draft());
    assert_eq!(runtime.unsent_text(), "notes");
    assert_eq!(
        runtime
            .attachments
            .iter()
            .map(|attachment| attachment.path.as_path())
            .collect::<Vec<_>>(),
        [std::path::Path::new(FILE)]
    );
}

/// This window's own first message, still queued behind its provider's start
/// when the other window's start replaces the pane, stays this window's
/// writing: its text and its attached file are both kept for the composer
/// that opens next.
#[test]
fn a_file_queued_behind_this_windows_own_start_comes_along() {
    const FILE: &str = "/repo/queued.txt";
    let mut peer = peer();
    with_own_store(&mut peer);
    write(&mut peer.app, peer.card, "my own first message");
    {
        let Some(CardRuntime::Chat(runtime)) = peer.app.cards.get_mut(&peer.card) else {
            panic!("expected a chat runtime");
        };
        runtime.replace_attachments(vec![Attachment::file(FILE)]);
    }
    let target = draft_runtime(&peer.app, peer.card).target;
    let save = peer.app.start_chat_draft(target);
    let (target, attempt, result) = super::first_start_checkpoint_tests::checkpoint(save);
    assert!(result.is_ok());
    drop(
        peer.app
            .handle_chat_ui(Action::DraftStartCheckpointed(target, attempt, result)),
    );
    match peer.app.cards.get(&peer.card) {
        Some(CardRuntime::Chat(runtime)) => assert!(
            runtime.queued.as_ref().is_some_and(|queued| queued
                .prompt
                .attachments
                .iter()
                .any(|attachment| attachment.path == std::path::Path::new(FILE))),
            "the file waits with the queued first message"
        ),
        _ => panic!("expected a chat runtime"),
    }

    // The daemon answers this window's publish of its own conversation, which
    // lost to the other window's, before the view shows the winner.
    let published = peer
        .app
        .shared_views
        .pending
        .iter()
        .map(|(operation, _, _)| *operation)
        .collect::<Vec<_>>();
    for operation in published {
        peer.app
            .acknowledge_view_edit(Scope::Channel(peer.channel), Some(operation));
    }
    let mut theirs = peer.draft.clone();
    theirs.id = TerminalId::new();
    drop(project(
        &mut peer.app,
        peer.channel,
        peer.card,
        CardKind::Chat(started(&theirs)),
    ));
    assert_eq!(
        peer.app.chat_ui.drafts.get(&peer.card).map(String::as_str),
        Some("my own first message")
    );
    assert_eq!(
        peer.app.chat_ui.draft_attachments[&peer.card]
            .iter()
            .map(|attachment| attachment.path.as_path())
            .collect::<Vec<_>>(),
        [std::path::Path::new(FILE)]
    );
}

#[test]
fn a_working_chat_close_answers_enter_and_escape_and_can_stop_asking() {
    use crate::app::dialog_ui::tests::{enter_control, key_press};
    use crate::settings::Confirmation::StopWorkingChat;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.toml");
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.settings_path = Some(path.clone());
    app.settings_write_blocked = false;
    let working = |app: &mut Cagents, thread| {
        let card = super::tests::live_chat_for_provider(app, Provider::Claude, Some(thread));
        let Some(CardRuntime::Chat(runtime)) = app.cards.get(&card) else {
            panic!("expected a chat runtime");
        };
        let handle = runtime.handle().unwrap();
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.busy = true;
        handle.publish_snapshot_for_test(snapshot);
        card
    };
    let confirm = || widget::Id::new("dialog.chat-close.confirm");
    let card = working(&mut app, "first-thread");

    // Closing stops the chat but keeps its conversation, so the question
    // opens on its answer and Enter gives it.
    let opening = app.update(Message::EndCard(card));
    assert!(app.chat_close_dialog_visible());
    assert_eq!(
        crate::app::tests::focused_element(app.chat_close_dialog(), opening),
        Some(confirm())
    );
    assert!(matches!(
        enter_control(app.chat_close_dialog(), confirm()),
        Message::ConfirmChatClose
    ));

    // Escape keeps the chat, and a tick only counts once the close goes ahead.
    drop(app.update(Message::DontAskAgain(StopWorkingChat, true)));
    drop(app.update(Message::KeyEvent {
        event: key_press(keyboard::key::Named::Escape),
        captured: false,
    }));
    assert!(!app.chat_close_dialog_visible());
    assert!(
        app.card_state(card)
            .is_some_and(|state| state.existence.is_open())
    );
    assert!(app.settings.asks(StopWorkingChat));

    drop(app.update(Message::EndCard(card)));
    assert!(app.chat_close_dialog_visible());
    assert!(
        !app.dialogs.dont_ask_again.contains(&StopWorkingChat),
        "a new question starts unticked"
    );
    drop(app.update(Message::DontAskAgain(StopWorkingChat, true)));
    drop(app.update(Message::ConfirmChatClose));
    assert!(!app.settings.asks(StopWorkingChat));
    app.save_settings_now().unwrap();
    assert!(!crate::settings::load(&path).unwrap().asks(StopWorkingChat));

    // Skipped, the next working chat closes without a question: at once, or
    // in its turn behind the close still under way.
    let skipped = working(&mut app, "skipped-thread");
    drop(app.update(Message::EndCard(skipped)));
    assert!(!app.chat_close_asked(skipped));
    assert!(!app.chat_close_dialog_visible());
    assert!(
        !app.card_state(skipped)
            .is_some_and(|state| state.existence.is_open())
            || app.chat_close_owned(skipped)
            || !app.terminal_close_state.queued.is_empty(),
        "the close goes ahead without asking"
    );

    // Turning the question back on in Settings asks again.
    let enable = app.update(Message::SettingsChanged {
        field: SettingsField::Confirm(StopWorkingChat),
        value: "true".into(),
    });
    crate::app::tests::settle_settings_task(&mut app, enable);
    assert!(crate::settings::load(&path).unwrap().asks(StopWorkingChat));
    let asked = working(&mut app, "asked-thread");
    drop(app.update(Message::EndCard(asked)));
    assert!(app.chat_close_asked(asked));
    assert!(app.chat_close_dialog_visible());
}

#[test]
fn a_refused_first_start_catches_up_after_the_winner_is_proven() {
    chat::attachment_assets::with_test_image(|image| {
        let mut peer = peer();
        let (writer, _) = crate::session::SessionRuntime::open(
            peer._directory.path().join("loser.sqlite3"),
            crate::model::BootId::new("losing-first-start"),
        )
        .unwrap();
        peer.app.session = Some(writer);
        write(&mut peer.app, peer.card, "my own first message");
        if let Some(CardRuntime::Chat(runtime)) = peer.app.cards.get_mut(&peer.card) {
            runtime.attachments.push(image.clone());
        }
        peer.app.persist();
        peer.app
            .session
            .as_ref()
            .unwrap()
            .flush(std::time::Duration::from_secs(5))
            .unwrap();
        let target = draft_runtime(&peer.app, peer.card).target;
        let save = peer
            .app
            .handle_chat_ui(Action::Submit(target, PromptMode::Send));
        let (target, attempt, result) = super::first_start_checkpoint_tests::checkpoint(save);
        assert!(result.is_ok(), "{result:?}");
        drop(
            peer.app
                .handle_chat_ui(Action::DraftStartCheckpointed(target, attempt, result)),
        );
        let rejected_target = attempt_target(&peer);
        let rejected = peer.app.chat_ui.attempt(peer.card).unwrap().session.clone();
        assert_ne!(rejected.id, peer.draft.id);
        assert!(draft_runtime(&peer.app, peer.card).queued.is_some());

        assert!(
            !peer.app.shared_views.pending.iter().any(|(_, _, change)| {
                matches!(change, Change::Update { pane, .. }
                if pane.id == peer.card && pane.kind == CardKind::Chat(rejected.clone()))
            }),
            "a local checkpoint cannot publish its candidate ahead of admission"
        );
        let mut winner = peer.draft.clone();
        winner.id = TerminalId::new();
        peer.app.workspace_model.views[0]
            .chat_pane_successions
            .push(crate::workspace_model::views::ChatPaneSuccession {
                pane: peer.card,
                previous: peer.draft.id,
                current: winner.id,
            });
        drop(project(
            &mut peer.app,
            peer.channel,
            peer.card,
            CardKind::Chat(winner.clone()),
        ));
        assert_eq!(draft_runtime(&peer.app, peer.card).session, winner);
        assert_eq!(attempt_target(&peer), rejected_target);

        let accepted = started(&winner);
        drop(project(
            &mut peer.app,
            peer.channel,
            peer.card,
            CardKind::Chat(accepted.clone()),
        ));
        assert!(peer.app.chat_is_draft(peer.card));
        assert_eq!(draft_runtime(&peer.app, peer.card).session.id, winner.id);
        assert_eq!(attempt_target(&peer), rejected_target);
        assert!(matches!(&peer.app.card_state(peer.card).unwrap().kind,
            CardKind::Chat(session) if session == &accepted));
        drop(peer.app.handle_chat_ui(Action::Ready(
            rejected_target,
            Ready(Arc::new(Mutex::new(Some(Err(chat::StartFailure::retry(
                "The workspace view changed",
            )))))),
        )));
        assert!(peer.app.chat_start_matches(peer.card, &accepted));
        assert!(matches!(
            peer.app.cards.get(&peer.card),
            Some(CardRuntime::Loading)
        ));
        assert_eq!(
            peer.app.chat_ui.drafts.get(&peer.card).map(String::as_str),
            Some("my own first message")
        );
        assert_eq!(
            peer.app.chat_ui.draft_attachments.get(&peer.card),
            Some(&vec![image])
        );
        assert!(peer.app.chat_ui.retiring.is_empty());
    });
}

/// This window changes the draft's permissions before another window's model
/// choice reaches it. Its update was built without the choice; neither the
/// window, while the update is on its way, nor the registry, once it takes
/// it, may drop the choice, and the permissions stay this window's.
#[test]
fn a_permission_change_keeps_a_model_another_window_chose_meanwhile() {
    let mut peer = peer();
    let target = draft_runtime(&peer.app, peer.card).target;
    Arc::make_mut(&mut peer.app.chat_runtime_mut(target).unwrap().snapshot)
        .capabilities
        .permission_modes = ["default", PLAN_MODE].map(String::from).to_vec();
    drop(peer.app.update(Message::ChatUi(Action::PermissionMode(
        target,
        PLAN_MODE.into(),
        false,
    ))));
    let (operation, _, change) = peer.app.shared_views.pending.last().unwrap().clone();
    let Change::Update { before, pane } = &change else {
        panic!("expected a pane update, not {change:?}");
    };
    let CardKind::Chat(permitted) = &pane.kind else {
        unreachable!()
    };
    assert_ne!(permitted.launch.recipe, peer.draft.launch.recipe);
    assert_eq!(permitted.launch.draft_model, None);

    // The other window's choice reaches the registry first.
    let mut chosen = peer.draft.clone();
    super::draft_choice::set(
        &mut chosen,
        &(Some("other-model".into()), Some("low".into())),
    );
    drop(project(
        &mut peer.app,
        peer.channel,
        peer.card,
        CardKind::Chat(chosen.clone()),
    ));
    let mut both = permitted.clone();
    super::draft_choice::carry(&chosen, &mut both);
    let shows_both = |app: &Cagents| {
        let runtime = draft_runtime(app, peer.card);
        assert_eq!(runtime.session, both);
        assert!(runtime.draft_model_chosen);
        assert_eq!(
            runtime.snapshot.selected_model.as_deref(),
            Some("other-model")
        );
        assert_eq!(runtime.snapshot.reasoning.as_deref(), Some("low"));
        assert_eq!(runtime.snapshot.permission_mode.as_deref(), Some(PLAN_MODE));
        assert_eq!(
            app.card_state(peer.card).map(|state| &state.kind),
            Some(&CardKind::Chat(both.clone()))
        );
    };
    shows_both(&peer.app);

    // The registry takes the update over the choice and keeps both.
    let mut registry = peer
        .app
        .workspace_model
        .views
        .iter()
        .find(|view| view.scope == Scope::Channel(peer.channel))
        .unwrap()
        .clone();
    assert!(!registry.source_update_conflicts(before, pane));
    assert!(registry.apply(&change).unwrap());
    let saved = registry.panes[0].kind.clone();
    assert_eq!(saved, CardKind::Chat(both.clone()));
    drop(project(&mut peer.app, peer.channel, peer.card, saved));
    peer.app
        .acknowledge_view_edit(Scope::Channel(peer.channel), Some(operation));
    assert!(peer.app.shared_views.pending.is_empty());
    shows_both(&peer.app);
}

#[test]
fn local_return_reports_peer_settings_changes_and_keeps_the_draft() {
    let mut peer = peer();
    let card = peer.card;
    write(&mut peer.app, card, "my unsent draft");
    let reader = draft_runtime(&peer.app, card).target;
    Arc::make_mut(&mut peer.app.chat_runtime_mut(reader).unwrap().snapshot)
        .capabilities
        .permission_modes = ["default", PLAN_MODE].map(String::from).to_vec();
    assert!(!peer.app.workspace_write_held());
    drop(peer.app.update(Message::ChatUi(Action::Switch(card))));
    let Some(Phase::Returning {
        target,
        local: Some(plan),
        ..
    }) = peer.app.chat_ui.phases.get(&card)
    else {
        panic!("expected a local terminal return in flight");
    };
    let target = *target;
    assert_eq!(plan.session, peer.draft);

    // A stale click in this window stays blocked. The other windows can
    // still save their choices through the ordinary shared view.
    drop(peer.app.update(Message::ChatUi(Action::PermissionMode(
        reader,
        PLAN_MODE.into(),
        false,
    ))));
    assert_eq!(draft_runtime(&peer.app, card).session, peer.draft);
    assert_eq!(
        peer.app.card_state(card).unwrap().kind,
        CardKind::Chat(peer.draft.clone())
    );

    let mut registry = peer.app.workspace_model.views[0].clone();
    let before = registry.panes[0].clone();
    let mut choice = before.clone();
    let CardKind::Chat(chosen) = &mut choice.kind else {
        unreachable!();
    };
    draft_choice::set(chosen, &(Some("peer-model".into()), Some("low".into())));
    assert!(
        registry
            .apply(&Change::Update {
                before: before.clone(),
                pane: choice,
            })
            .unwrap()
    );

    let mut launch = before.clone();
    let CardKind::Chat(configured) = &mut launch.kind else {
        unreachable!();
    };
    set_peer_draft_account(configured);
    set_draft_permission_mode(&mut configured.launch.recipe, Provider::Claude, PLAN_MODE);
    assert!(!registry.source_update_conflicts(&before, &launch));
    assert!(
        registry
            .apply(&Change::Update {
                before,
                pane: launch
            })
            .unwrap()
    );
    let saved = registry.panes[0].kind.clone();
    let CardKind::Chat(revised) = &saved else {
        unreachable!();
    };
    assert_ne!(revised.launch.recipe, peer.draft.launch.recipe);
    assert_eq!(
        draft_choice::get(revised),
        Some((Some("peer-model".into()), Some("low".into())))
    );
    drop(project(&mut peer.app, peer.channel, card, saved.clone()));
    assert_eq!(peer.app.card_state(card).unwrap().kind, saved);
    assert_eq!(draft_runtime(&peer.app, card).session, peer.draft);

    drop(
        peer.app
            .update(Message::ChatUi(Action::ReturnedLocally(target, Ok(())))),
    );

    let notice = peer
        .app
        .notices
        .recent()
        .find(|entry| entry.notice.key == Some(NoticeKey::ChatReturn(card)))
        .expect("the return reports why the terminal did not open");
    assert_eq!(notice.notice.raised, Raised::Asked);
    assert!(
        notice
            .notice
            .details
            .as_deref()
            .is_some_and(|detail| detail.contains("settings changed"))
    );
    assert_eq!(peer.app.card_state(card).unwrap().kind, saved);
    assert!(peer.app.card_state(card).unwrap().existence.is_open());
    let runtime = draft_runtime(&peer.app, card);
    assert_eq!(&runtime.session, revised);
    assert_eq!(runtime.composer.text().trim_end(), "my unsent draft");
    assert_eq!(
        runtime.snapshot.selected_model.as_deref(),
        Some("peer-model")
    );
    assert_eq!(runtime.snapshot.reasoning.as_deref(), Some("low"));
    assert_eq!(runtime.snapshot.permission_mode.as_deref(), Some(PLAN_MODE));
    assert!(peer.app.chat_ui.phases.is_empty());
    assert_eq!(peer.app.workspace.order().collect::<Vec<_>>(), [card]);
    assert!(peer.app.chat_switch_blocker(card).is_none());

    drop(peer.app.update(Message::ChatUi(Action::Switch(card))));
    let Some(Phase::Returning {
        local: Some(plan), ..
    }) = peer.app.chat_ui.phases.get(&card)
    else {
        panic!("expected a retry using the revised draft");
    };
    assert_eq!(&plan.session, revised);
    assert!(
        plan.launch
            .arguments
            .windows(2)
            .any(|args| args[0] == "--permission-mode" && args[1] == PLAN_MODE)
    );
}

fn set_peer_draft_account(draft: &mut chat::Session) {
    let recipe = &mut draft.launch.recipe;
    let account = Account::managed(
        Provider::Claude,
        uuid::Uuid::new_v4(),
        recipe.working_directory.join("peer-account"),
    );
    bind_chat_account(recipe, &account).unwrap();
}

fn close_during_local_return(peer: &mut Peer) -> Target {
    let card = peer.card;
    drop(peer.app.update(Message::ChatUi(Action::Switch(card))));
    drop(peer.app.update(Message::CloseCard(card)));
    let Some(Phase::Returning {
        target,
        local: Some(_),
        close_requested: true,
    }) = peer.app.chat_ui.phases.get(&card)
    else {
        panic!("expected Close to wait for the local return");
    };
    assert!(matches!(
        peer.app.shared_views.removals.get(&card),
        Some(Some(_))
    ));
    *target
}

fn project_peer_model_choice(peer: &mut Peer) -> chat::Session {
    let mut saved = peer.draft.clone();
    draft_choice::set(&mut saved, &(Some("peer-model".into()), Some("low".into())));
    drop(project(
        &mut peer.app,
        peer.channel,
        peer.card,
        CardKind::Chat(saved.clone()),
    ));
    saved
}

fn pending_closes(peer: &Peer) -> impl Iterator<Item = &(uuid::Uuid, Scope, Change)> {
    peer.app
        .shared_views
        .pending
        .iter()
        .filter(move |(_, _, change)| {
            change.pane_id() == peer.card
                && matches!(change, Change::Remove { .. } | Change::RemoveSource { .. })
        })
}

#[test]
fn close_during_local_return_uses_original_capture_after_peer_model_change() {
    let mut peer = peer();
    let card = peer.card;
    let before = peer.app.workspace_model.views[0].panes[0].clone();
    let target = close_during_local_return(&mut peer);
    let saved = project_peer_model_choice(&mut peer);
    assert_eq!(
        peer.app.card_state(card).unwrap().kind,
        CardKind::Chat(saved)
    );
    assert_eq!(draft_runtime(&peer.app, card).session, peer.draft);

    drop(
        peer.app
            .update(Message::ChatUi(Action::ReturnedLocally(target, Ok(())))),
    );
    assert!(!peer.app.chat_ui.phases.contains_key(&card));
    assert!(!peer.app.card_state(card).unwrap().existence.is_open());
    assert!(!peer.app.workspace.order().any(|id| id == card));
    assert!(
        !peer.app.durable.cards.iter().any(|state| {
            state.existence.is_open() && matches!(state.kind, CardKind::Terminal(_))
        })
    );
    peer.app.publish_view_changes();
    let published = pending_closes(&peer).cloned().collect::<Vec<_>>();
    let [
        (
            _,
            scope,
            Change::RemoveSource {
                before: captured, ..
            },
        ),
    ] = published.as_slice()
    else {
        panic!("expected one removal with captured authority, got {published:?}");
    };
    assert_eq!(scope, &Scope::Channel(peer.channel));
    assert_eq!(captured, &before);

    drop(
        peer.app
            .update(Message::ChatUi(Action::ReturnedLocally(target, Ok(())))),
    );
    peer.app.publish_view_changes();
    assert!(pending_closes(&peer).eq(&published));
}

fn assert_close_keeps_peer_draft(peer: &Peer, saved: &chat::Session) {
    let card = peer.card;
    let state = peer.app.card_state(card).unwrap();
    assert!(state.existence.is_open());
    assert_eq!(state.kind, CardKind::Chat(saved.clone()));
    assert_eq!(&draft_runtime(&peer.app, card).session, saved);
    assert_eq!(peer.app.workspace.order().collect::<Vec<_>>(), [card]);
    assert!(!peer.app.chat_ui.phases.contains_key(&card));
    assert!(pending_closes(peer).next().is_none());
    assert!(!peer.app.durable.pending_pane_closes.contains_key(&card));
    assert!(peer.app.notice_stands(NoticeKey::CloseKept(card)));
}

#[test]
fn close_during_local_return_keeps_a_draft_with_changed_account_or_permission() {
    for edit_account in [true, false] {
        let mut peer = peer();
        let card = peer.card;
        write(&mut peer.app, card, "my unsent draft");
        let target = close_during_local_return(&mut peer);
        let mut saved = peer.draft.clone();
        if edit_account {
            set_peer_draft_account(&mut saved);
        } else {
            set_draft_permission_mode(&mut saved.launch.recipe, Provider::Claude, PLAN_MODE);
        }
        assert_ne!(saved.launch.recipe, peer.draft.launch.recipe);
        drop(project(
            &mut peer.app,
            peer.channel,
            card,
            CardKind::Chat(saved.clone()),
        ));
        assert_eq!(draft_runtime(&peer.app, card).session, peer.draft);

        drop(
            peer.app
                .update(Message::ChatUi(Action::ReturnedLocally(target, Ok(())))),
        );
        peer.app.publish_view_changes();
        assert_close_keeps_peer_draft(&peer, &saved);
        assert_eq!(
            draft_runtime(&peer.app, card).composer.text().trim_end(),
            "my unsent draft"
        );
    }
}

#[test]
fn close_during_local_return_does_not_replace_a_missing_capture() {
    let mut peer = peer();
    let target = close_during_local_return(&mut peer);
    let saved = project_peer_model_choice(&mut peer);
    // A receipt can outlive its close reservation. The next capture must
    // belong to a new Close, even when the registry still has this draft.
    assert!(matches!(
        peer.app.shared_views.removals.remove(&peer.card),
        Some(Some(_))
    ));

    drop(
        peer.app
            .update(Message::ChatUi(Action::ReturnedLocally(target, Ok(())))),
    );
    peer.app.publish_view_changes();
    assert_close_keeps_peer_draft(&peer, &saved);
    assert!(!peer.app.shared_views.removals.contains_key(&peer.card));
}

/// Sends the draft `peer` shows.
fn send(peer: &mut Peer) -> Task<Message> {
    let target = draft_runtime(&peer.app, peer.card).target;
    peer.app
        .handle_chat_ui(Action::Submit(target, PromptMode::Send))
}

/// Gives the card `kind` behind its composer's back.
fn store(peer: &mut Peer, kind: CardKind) {
    peer.app.card_state_mut(peer.card).unwrap().kind = kind;
}

/// Asserts that the composer holds `text` and says why it was not sent.
fn kept(peer: &Peer, text: &str) {
    let runtime = draft_runtime(&peer.app, peer.card);
    assert_eq!(runtime.composer.text().trim_end(), text);
    assert!(
        runtime.composer_note().is_some(),
        "a Send that does nothing says why"
    );
    assert!(!peer.app.chat_start_pending(peer.card));
}

#[test]
fn sending_a_draft_left_on_another_conversation_moves_it_onto_its_cards() {
    let mut peer = peer();
    write(&mut peer.app, peer.card, "first prompt");
    let mut replacement = peer.draft.clone();
    replacement.id = TerminalId::new();
    store(&mut peer, CardKind::Chat(replacement.clone()));

    drop(send(&mut peer));

    kept(&peer, "first prompt");
    assert_eq!(draft_runtime(&peer.app, peer.card).session, replacement);
}

#[test]
fn sending_a_draft_with_other_launch_options_adopts_its_cards() {
    let mut peer = peer();
    write(&mut peer.app, peer.card, "first prompt");
    let mut changed = peer.draft.clone();
    changed
        .launch
        .recipe
        .environment
        .insert("CLAUDE_CONFIG_DIR".into(), "/elsewhere".into());
    store(&mut peer, CardKind::Chat(changed.clone()));

    drop(send(&mut peer));

    kept(&peer, "first prompt");
    assert_eq!(draft_runtime(&peer.app, peer.card).session, changed);
}

#[test]
fn sending_a_draft_another_window_started_attaches_it_with_its_message() {
    let mut peer = peer();
    write(&mut peer.app, peer.card, "first prompt");
    let accepted = started(&peer.draft);
    store(&mut peer, CardKind::Chat(accepted.clone()));
    let view = &mut peer.app.workspace_model.views[0];
    view.panes[0].kind = CardKind::Chat(accepted.clone());

    drop(send(&mut peer));

    assert!(peer.app.chat_start_matches(peer.card, &accepted));
    assert_eq!(
        peer.app.chat_ui.drafts.get(&peer.card).map(String::as_str),
        Some("first prompt")
    );
    assert!(
        peer.app.status.is_some(),
        "the composer that held the reason is gone"
    );
}

#[test]
fn sending_a_draft_whose_pane_moves_says_so() {
    let _admission = attachment_draft::test_admission();
    let mut peer = peer();
    write(&mut peer.app, peer.card, "first prompt");
    let target = draft_runtime(&peer.app, peer.card).target;
    let runtime = peer.app.chat_runtime_mut(target).unwrap();
    runtime
        .composer
        .perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
    let paste = runtime.begin_text_paste();
    peer.app.mark_pane_moving(peer.card);

    assert_send_refusal(target, SendRefusal::PaneMoving, "first prompt", || {
        drop(send(&mut peer));
    });

    kept(&peer, "first prompt");
    let runtime = draft_runtime(&peer.app, peer.card);
    assert_eq!(runtime.composer_note(), Some(PANE_MOVING));
    assert!(!runtime.attachment_inserts.admission.has_pending_send());

    drop(peer.app.update(Message::ChatUi(Action::PastedText(
        paste,
        Ok(Some(" with pasted text".into())),
    ))));
    let runtime = draft_runtime(&peer.app, peer.card);
    assert_eq!(
        runtime.composer.text().trim_end(),
        "first prompt with pasted text"
    );
    assert!(!peer.app.chat_start_pending(peer.card));
}

#[test]
fn sending_a_draft_under_its_file_chooser_says_so() {
    let _admission = attachment_draft::test_admission();
    let mut peer = peer();
    write(&mut peer.app, peer.card, "first prompt");
    let target = draft_runtime(&peer.app, peer.card).target;
    drop(peer.app.update(Message::ChatUi(Action::Attach(target))));
    let choice = attachment_inserts::Work::from_pending(
        draft_runtime(&peer.app, peer.card)
            .attachment_inserts
            .admission
            .pending_chooser()
            .expect("Attach opened the chooser"),
    );

    assert_send_refusal(target, SendRefusal::FileChooserOpen, "first prompt", || {
        send_through_window(&mut peer);
    });
    kept(&peer, "first prompt");
    let runtime = draft_runtime(&peer.app, peer.card);
    assert_eq!(runtime.composer_note(), Some(CHOOSING_REFUSAL));
    assert!(!runtime.attachment_inserts.admission.has_pending_send());

    drop(
        peer.app
            .update(Message::ChatUi(Action::Attached(choice, Ok(None)))),
    );
    kept(&peer, "first prompt");
}

#[test]
fn a_send_from_a_replaced_composer_reports_where_it_stopped() {
    for control in [false, true] {
        let mut peer = peer();
        write(&mut peer.app, peer.card, "Keep the current draft");
        peer.app.card_state_mut(peer.card).unwrap().title = "Project chat".into();
        peer.app.notices.clear();
        let current = draft_runtime(&peer.app, peer.card).target;
        let stale = Target {
            generation: current.generation.wrapping_sub(1),
            ..current
        };
        assert_send_refusal(
            stale,
            SendRefusal::StaleComposer,
            "Keep the current draft",
            || {
                let action = if control {
                    Action::SubmitControl(stale, PromptMode::Send)
                } else {
                    Action::Submit(stale, PromptMode::Send)
                };
                drop(peer.app.update(Message::ChatUi(action)));
            },
        );

        let runtime = draft_runtime(&peer.app, peer.card);
        assert_eq!(runtime.composer.text().trim_end(), "Keep the current draft");
        assert!(runtime.composer_note().is_none());
        assert!(!peer.app.chat_start_pending(peer.card));
        let mut notices = peer.app.notices.recent();
        let notice = notices.next().expect("the stale Send is reported");
        assert_eq!(
            notice.notice.message,
            "Couldn’t send from “Project chat”. This draft changed before it could be sent. Check it and send it again."
        );
        assert_eq!(notice.repeats, 1);
        assert!(notices.next().is_none());
    }
}

#[test]
fn sending_from_a_missing_card_has_its_own_refusal() {
    let mut peer = peer();
    let target = Target {
        card: CardId::new(),
        generation: 1,
    };
    assert_send_refusal(
        target,
        SendRefusal::CardStateMissing,
        "unrelated draft",
        || {
            drop(
                peer.app
                    .update(Message::ChatUi(Action::Submit(target, PromptMode::Send))),
            );
        },
    );
    assert_eq!(
        peer.app.notices.recent().next().unwrap().notice.message,
        "Couldn’t send from another pane. The chat pane is unavailable."
    );
}

#[test]
fn a_parked_drafts_send_refusal_stays_with_its_composer() {
    let mut peer = peer();
    write(&mut peer.app, peer.card, "Keep the parked draft");
    let Some(CardRuntime::Chat(runtime)) = peer.app.cards.remove(&peer.card) else {
        panic!("expected the chat runtime to park");
    };
    let target = runtime.target;
    peer.app.chat_ui.parked.insert(peer.card, runtime);
    assert_send_refusal(
        target,
        SendRefusal::StaleComposer,
        "Keep the parked draft",
        || {
            drop(
                peer.app
                    .handle_chat_ui(Action::Submit(target, PromptMode::Send)),
            );
        },
    );
    let parked = &peer.app.chat_ui.parked[&peer.card];
    assert_eq!(parked.composer.text().trim_end(), "Keep the parked draft");
    assert_eq!(parked.composer_note(), Some(STALE_COMPOSER));
    assert!(peer.app.status.is_none());
}

#[test]
fn starting_a_draft_while_the_workspace_reopens_is_reported() {
    let mut peer = peer();
    write(&mut peer.app, peer.card, "Keep the draft during reopening");
    let target = draft_runtime(&peer.app, peer.card).target;
    peer.app.set_workspace_reopening(Some(
        crate::app::shared_views::WorkspaceReopening::Unverified,
    ));
    assert_send_refusal(
        target,
        SendRefusal::WorkspaceReopening,
        "Keep the draft during reopening",
        || {
            drop(peer.app.start_chat_draft(target));
        },
    );
    kept(&peer, "Keep the draft during reopening");
    assert_eq!(
        draft_runtime(&peer.app, peer.card).composer_note(),
        Some(WORKSPACE_REFUSAL),
    );
}

#[test]
fn draft_account_selection_distinguishes_a_pending_start_and_a_provider_mismatch() {
    let mut peer = peer();
    write(&mut peer.app, peer.card, "Keep the draft while routing");
    let target = draft_runtime(&peer.app, peer.card).target;
    let account = Account::managed(
        Provider::Codex,
        uuid::Uuid::new_v4(),
        peer._directory.path().into(),
    );
    let cases = [
        (false, SendRefusal::AccountProviderMismatch),
        (true, SendRefusal::Starting),
    ];
    for (starting, expected) in cases {
        if starting {
            peer.app
                .chat_ui
                .phases
                .insert(peer.card, Phase::SavingDraft { target });
        }
        let Err((reason, note)) = peer.app.select_chat_draft_account(target, &account, true) else {
            panic!("the account change is refused");
        };
        assert_eq!(reason, expected);
        assert_send_refusal(target, expected, "Keep the draft while routing", || {
            drop(peer.app.decline_send(target, reason, &note));
        });
        let runtime = draft_runtime(&peer.app, peer.card);
        assert_eq!(runtime.composer_note(), Some(note.as_str()));
        assert_eq!(
            runtime.composer.text().trim_end(),
            "Keep the draft while routing"
        );
    }
}

#[test]
fn sending_a_draft_whose_pane_holds_no_chat_says_so() {
    let mut peer = peer();
    write(&mut peer.app, peer.card, "first prompt");
    store(&mut peer, CardKind::Work);

    drop(send(&mut peer));

    kept(&peer, "first prompt");
}

#[test]
fn sending_a_draft_started_out_of_view_does_not_offer_another_send() {
    let mut peer = peer();
    write(&mut peer.app, peer.card, "first prompt");
    let accepted = started(&peer.draft);
    store(&mut peer, CardKind::Chat(accepted));

    drop(send(&mut peer));

    kept(&peer, "first prompt");
    let note = draft_runtime(&peer.app, peer.card).composer_note();
    assert_eq!(note, Some(ALREADY_STARTED));
}

/// Sends the draft `peer` shows as its Send control does, through the window.
fn send_through_window(peer: &mut Peer) {
    let target = draft_runtime(&peer.app, peer.card).target;
    drop(cosmic::Application::update(
        &mut peer.app,
        Message::ChatUi(Action::SubmitControl(target, PromptMode::Send)),
    ));
}

#[test]
fn a_menu_left_open_does_not_swallow_a_send() {
    let mut peer = peer();
    write(&mut peer.app, peer.card, "first prompt");
    let _ = peer
        .app
        .open_chrome_popup(crate::app::chrome_ui::Popup::Device);
    assert!(peer.app.chrome_ui.is_open());
    // The composer's own gate answers once the menu lets the message by.
    peer.app.mark_pane_moving(peer.card);

    send_through_window(&mut peer);

    assert!(!peer.app.chrome_ui.is_open());
    kept(&peer, "first prompt");
}

#[test]
fn a_send_while_an_update_is_prepared_says_so() {
    let mut peer = peer();
    write(&mut peer.app, peer.card, "first prompt");
    peer.app.window_exit.update_prepared = true;

    let target = draft_runtime(&peer.app, peer.card).target;
    assert_send_refusal(target, SendRefusal::UpdatePrepared, "first prompt", || {
        send_through_window(&mut peer);
    });

    kept(&peer, "first prompt");
}

#[test]
fn a_rename_left_open_does_not_swallow_a_send() {
    let mut peer = peer();
    write(&mut peer.app, peer.card, "first prompt");
    let rename = crate::app::chrome_ui::Action::Rename(peer.card);
    drop(cosmic::Application::update(
        &mut peer.app,
        Message::ChromeUi(rename),
    ));
    assert!(peer.app.chrome_ui.is_open());
    peer.app.mark_pane_moving(peer.card);

    send_through_window(&mut peer);

    assert!(
        peer.app.chrome_ui.is_open(),
        "the rename keeps what it holds"
    );
    kept(&peer, "first prompt");
}

#[test]
fn a_send_past_a_menu_reaches_the_start() {
    let mut peer = peer();
    write(&mut peer.app, peer.card, "first prompt");
    let _ = peer
        .app
        .open_chrome_popup(crate::app::chrome_ui::Popup::Device);

    send_through_window(&mut peer);

    assert!(!peer.app.chrome_ui.is_open());
    assert!(
        peer.app.chat_start_pending(peer.card)
            || draft_runtime(&peer.app, peer.card).error.is_some(),
        "the Send reaches storage, which answers it"
    );
}

#[test]
fn a_send_under_a_dialog_says_so() {
    let mut peer = peer();
    write(&mut peer.app, peer.card, "first prompt");
    peer.app.settings_ui.reset_confirm = true;
    assert!(peer.app.modal_is_open());

    let target = draft_runtime(&peer.app, peer.card).target;
    assert_send_refusal(target, SendRefusal::DialogOpen, "first prompt", || {
        send_through_window(&mut peer);
    });

    kept(&peer, "first prompt");
}

#[test]
fn a_moving_pane_keeps_its_cards_conversation_under_account_routing() {
    let mut peer = peer();
    write(&mut peer.app, peer.card, "first prompt");
    let mut replacement = peer.draft.clone();
    replacement.id = TerminalId::new();
    store(&mut peer, CardKind::Chat(replacement.clone()));
    peer.app.mark_pane_moving(peer.card);

    drop(send(&mut peer));

    kept(&peer, "first prompt");
    let note = draft_runtime(&peer.app, peer.card).composer_note();
    assert_eq!(note, Some(PANE_MOVING));
    assert!(matches!(
        peer.app.card_state(peer.card).map(|state| &state.kind),
        Some(CardKind::Chat(stored)) if stored == &replacement
    ));
}

#[test]
fn a_turned_away_send_says_its_message_was_kept_once_the_conversation_attaches() {
    let mut peer = peer();
    write(&mut peer.app, peer.card, "first prompt");
    let accepted = started(&peer.draft);
    store(&mut peer, CardKind::Chat(accepted.clone()));
    drop(send(&mut peer));
    assert!(peer.app.status.is_none());

    // The shared view catches up later, as when a paste had held it back.
    assert!(
        peer.app
            .release_draft_started_elsewhere(peer.card, &accepted)
    );

    assert!(peer.app.status.is_some());
}

/// A message from elsewhere resumes a paused chat in another session. Who read
/// far back in it stays at those rows until the resumed agent has loaded them,
/// and who was at the end goes on to what it says next.
#[test]
fn a_reader_far_back_stays_there_as_their_chat_is_resumed_elsewhere() {
    use super::tests::{chat_runtime, chat_runtime_mut, presentation_text, publish};
    use crate::workspace_widget::WorkspaceViewportEvent;
    let name = |index: u64| format!("msg_{index}:0");
    // The conversation has `newest` messages by then.
    let show = |snapshot: &mut Snapshot, range: std::ops::Range<u64>, newest: u64| {
        snapshot.has_earlier = range.start > 0;
        snapshot.has_later = range.end < newest;
        snapshot.history.before = range.start;
        snapshot.history.after = newest.saturating_sub(range.end);
        snapshot.items = range
            .map(|index| presentation_text(&name(index), &format!("What {index} says")))
            .collect();
    };
    for (reads_back, newer) in [(true, 20), (true, 0), (false, 20)] {
        let mut peer = peer();
        let size = |app: &mut Cagents| {
            drop(app.update(Message::Viewport {
                generation: app.workspace_view_generation,
                event: WorkspaceViewportEvent::Resized(1_600.0),
            }));
        };
        size(&mut peer.app);
        let (paused, handle) = taking_back(&mut peer, &[]);
        let target = chat_runtime(&peer.app, peer.card).target;
        publish(&mut peer.app, target, &handle, |snapshot| {
            show(snapshot, 200..328, 500);
            snapshot.exited = true;
        });
        assert!(chat_runtime(&peer.app, peer.card).has_a_look());
        if reads_back {
            let memory = &chat_runtime(&peer.app, peer.card).scroll_memory;
            memory.save_window(None, &[&name(205), &name(206)]);
        }

        let resumed = goes_on(&mut peer, &paused);
        let mut newest = named(&resumed);
        show(&mut newest, 480..500 + newer, 500 + newer);
        let handle = Arc::new(ClientHandle::fixture(resumed.clone(), newest));
        connect(&mut peer, &handle);
        size(&mut peer.app);
        let runtime = chat_runtime(&peer.app, peer.card);
        assert_eq!(runtime.session.id, resumed.id);
        assert!(!runtime.snapshot.exited);
        let shows = |runtime: &Runtime, index: u64| {
            (runtime.snapshot.items.iter()).any(|item| item.id == name(index))
        };
        assert_eq!(runtime.kept_place.is_some(), reads_back);
        assert_eq!(shows(runtime, 205), reads_back);
        assert_eq!(shows(runtime, 499 + newer), !reads_back);
        if !reads_back {
            continue;
        }

        let target = runtime.target;
        // They are in the middle of what is drawn.
        chat_runtime_mut(&mut peer.app, peer.card).scroll =
            super::view::Scroll::new(4_000.0, 10_000.0, 400.0);
        publish(&mut peer.app, target, &handle, |snapshot| {
            show(snapshot, 190..318, 500 + newer);
        });
        let runtime = chat_runtime_mut(&mut peer.app, peer.card);
        assert!(runtime.kept_place.is_none());
        assert!(shows(runtime, 190) && shows(runtime, 317));
        let reading = runtime.scroll_memory.reading(None).unwrap();
        assert_eq!(reading.rows().next().unwrap().0, name(205));
        // The answer that resumed it is new to them.
        assert_eq!(runtime.unseen_activity, newer > 0);
    }
}
