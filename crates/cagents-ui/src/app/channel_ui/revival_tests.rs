//! Reopening a card closed in a channel returns it to that channel, including
//! one that retired when its last card closed.

use super::*;
use crate::app::workspace_model_sync::{ModelUpdate, test_server};
use crate::persistence::SavedConversation;
use crate::workspace_model::{
    ModelChannel,
    delta::{EditEffects, EditReceipt, ViewRevision},
    views::{Change, Pane, Scope, View},
};
use workspace_widget::GlobalShortcut as Command;

const TITLE: &str = "Explain the parser";

struct Fixture {
    app: Cagents,
    directory: tempfile::TempDir,
    project: ProjectId,
    channel: ChannelId,
    card: CardId,
    home: crate::workspace_model::ChannelIncarnation,
    sent_retirement: Option<ModelEdit>,
    /// A conversation opened beside it and never sent, which no shared view
    /// lists until its first send.
    unsent: Option<CardId>,
}

/// A project at a real directory with one shared channel, entered, whose only
/// card is a saved conversation the registry's view also holds.
fn fixture() -> Fixture {
    fixture_with(false)
}

fn fixture_with(unsent: bool) -> Fixture {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().to_path_buf();
    let mut app = super::super::tests::context_inspector_test_app(true);
    let project = ProjectId::new();
    let channel = ChannelId::new();
    let home = crate::workspace_model::ChannelIncarnation {
        registry: uuid::Uuid::new_v4(),
        channel,
        creation_ordinal: 4,
    };
    let mut session = crate::chat::fresh_session(
        crate::agent::Provider::Claude,
        TerminalId::new(),
        path.clone(),
        &crate::account::Account::system(crate::agent::Provider::Claude),
    )
    .unwrap();
    session.launch.session_id = Some("f0e49307-af96-4edd-b23f-60b185fe4fea".into());
    // A saved conversation that ran carries the proof of its last start.
    session.proof = Some(crate::model::HostSessionProof {
        host_session_id: "saved-owner".into(),
        boot_id: "fixture-boot".into(),
        host_incarnation: "saved-incarnation".into(),
    });
    let durable = Arc::make_mut(&mut app.durable);
    let mut chat = durable.cards[0].clone();
    let card = CardId::new();
    chat.id = card;
    chat.kind = CardKind::Chat(session);
    chat.title = TITLE.into();
    let draft = unsent.then(|| {
        let mut draft = chat.clone();
        draft.id = CardId::new();
        draft.title = "Claude chat".into();
        draft.kind = CardKind::Chat(
            crate::chat::fresh_session(
                crate::agent::Provider::Claude,
                TerminalId::new(),
                path.clone(),
                &crate::account::Account::system(crate::agent::Provider::Claude),
            )
            .unwrap(),
        );
        draft
    });
    durable.cards.push(chat);
    let unsent = draft.map(|draft| {
        let id = draft.id;
        durable.cards.push(draft);
        id
    });
    durable.channels.push(ProjectChannel {
        title_source: crate::model::ChannelTitleSource::Manual,
        id: channel,
        project_id: project,
        title: "Investigation".into(),
        ordinal: home.creation_ordinal,
        shared: true,
        cards: std::iter::once(card).chain(unsent).collect(),
        focused: Some(card),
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
    app.workspace_model.identity = home.registry;
    // The registry lists every project its channels belong to; closing a
    // shared pane checks its source against that.
    app.workspace_model
        .projects
        .push(crate::workspace_model::ModelProject {
            repository: path.clone(),
            name: "project".into(),
            kind: Default::default(),
            ordinal: 1,
        });
    app.workspace_model.channels.push(ModelChannel {
        id: channel,
        repository: path,
        title: "Investigation".into(),
        title_source: crate::model::ChannelTitleSource::Manual,
        ordinal: home.creation_ordinal,
        checkout: None,
        internal: false,
        agent_title: None,
    });
    let pane = Pane::from_card(app.card_state(card).unwrap(), None).unwrap();
    app.workspace_model.views.push(View {
        scope: Scope::Channel(channel),
        revision: 7,
        panes: vec![pane],
        retired: vec![],
        chat_pane_successions: Vec::new(),
    });
    let panes = app.workspace_model.views[0].panes.clone();
    app.shared_views.initialize(Scope::Channel(channel), panes);
    app.refresh_sidebar_channels();
    drop(app.select_channel(channel));
    assert_eq!(app.durable.active_channel, Some(channel));
    assert!(app.workspace.order().any(|id| id == card));
    Fixture {
        app,
        directory,
        project,
        channel,
        card,
        home,
        sent_retirement: None,
        unsent,
    }
}

impl Fixture {
    /// Closes the channel's only card the way the user does.
    fn close_card(&mut self) {
        self.app.workspace.request_close(self.card).unwrap();
        drop(self.app.commit_card_removal(self.card, None).unwrap());
        assert!(
            self.app
                .channel_ui
                .retire_candidates
                .contains_key(&self.home)
        );
    }

    /// The registry's view of the channel settles empty, and the window asks
    /// it to retire the channel.
    fn send_retirement(&mut self) -> TestModelRequests {
        let (send, received) = test_model_channel();
        self.app.workspace_model_tx = send;
        let view = &mut self.app.workspace_model.views[0];
        view.panes.clear();
        view.retired.push(self.card);
        view.revision = 8;
        self.app.retire_settled_empty_channels();
        let edit = received.try_recv().unwrap();
        assert_eq!(
            edit,
            ModelEdit::RetireEmptyChannel {
                home: self.home,
                expected_view_revision: 8,
            }
        );
        self.sent_retirement = Some(edit);
        received
    }

    /// The registry's receipt names either the removed channel or the
    /// canonical row it decided to keep.
    fn answer_retirement(&mut self, retired: bool) {
        let sequence = self
            .app
            .workspace_model
            .sequence
            .max(self.app.shared_views.snapshot_sequence);
        let changed = retired && self.app.workspace_model.channel(self.channel).is_some();
        self.answer_retirement_at(retired, sequence + u64::from(changed));
    }

    fn answer_retirement_at(&mut self, retired: bool, sequence: u64) {
        let channel = self.channel;
        let model = &self.app.workspace_model;
        let edit = self.sent_retirement.take().unwrap_or_else(|| {
            let (expected_view_revision, _) = self.app.channel_ui.retiring[&channel];
            ModelEdit::RetireEmptyChannel {
                home: self.home,
                expected_view_revision,
            }
        });
        let effects = if retired {
            self.channel_removal_effects()
        } else {
            EditEffects {
                channels: vec![model.channel(channel).unwrap().clone()],
                ..EditEffects::default()
            }
        };
        let receipt = test_server::published(
            edit.into(),
            EditReceipt {
                identity: model.identity,
                sequence,
                effects,
            },
            vec![],
        );
        drop(self.app.apply_workspace_model_update(receipt));
        assert!(!self.app.channel_ui.retiring.contains_key(&channel));
    }

    fn channel_removal_effects(&self) -> EditEffects {
        let scope = Scope::Channel(self.channel);
        let view = self
            .app
            .workspace_model
            .views
            .iter()
            .find(|view| view.scope == scope);
        EditEffects {
            views: view
                .map(|view| ViewRevision {
                    scope,
                    before: Some(view.revision),
                    after: None,
                })
                .into_iter()
                .collect(),
            closed: view
                .into_iter()
                .flat_map(|view| &view.panes)
                .map(|pane| pane.id)
                .collect(),
            removed_channels: vec![self.channel],
            ..EditEffects::default()
        }
    }

    fn peer_deletion(&self, sequence: u64) -> ModelUpdate {
        test_server::observed(
            &self.app.workspace_model,
            sequence,
            ModelEdit::DeleteChannel { id: self.channel },
            self.channel_removal_effects(),
        )
    }

    /// The registry retires the channel, and the window learns it.
    fn retire(&mut self) -> TestModelRequests {
        let received = self.send_retirement();
        let channel = self.channel;
        self.answer_retirement(true);
        assert!(
            !self
                .app
                .durable
                .channels
                .iter()
                .any(|row| row.id == channel)
        );
        assert_eq!(self.app.durable.active_channel, None);
        assert_eq!(
            self.app.active_workspace.as_deref(),
            Some(self.directory.path())
        );
        while received.try_recv().is_ok() {}
        received
    }

    /// Another window closes the channel's only pane. The registry's view
    /// settles empty and this window's card closes with it, but nothing here
    /// closed a card, so nothing captures the channel for retirement.
    fn empty_from_elsewhere(&mut self) {
        let mut removed = self.app.workspace_model.clone();
        removed
            .views
            .iter_mut()
            .find(|view| view.scope == Scope::Channel(self.channel))
            .unwrap()
            .apply(&Change::Remove { id: self.card })
            .unwrap();
        removed.sequence += 1;
        drop(self.app.apply_workspace_model_update(
            super::super::workspace_model_sync::ModelUpdate::Read(removed),
        ));
        let state = self.app.card_state(self.card).unwrap();
        assert!(!state.existence.is_open());
        assert!(self.app.channel_ui.retire_candidates.is_empty());
        assert!(self.app.channel_ui.retiring.is_empty());
    }

    /// Makes the channel's title the one its conversation suggested rather
    /// than a name the person gave, here and in the registry.
    fn title_by_conversation(&mut self) {
        let source = crate::model::ChannelTitleSource::Prompt;
        let channel = self.channel;
        for row in &mut Arc::make_mut(&mut self.app.durable).channels {
            if row.id == channel {
                row.title_source = source;
            }
        }
        for row in &mut self.app.workspace_model.channels {
            if row.id == channel {
                row.title_source = source;
            }
        }
    }

    /// The registry's settled revision of the channel's view.
    fn view_revision(&self) -> u64 {
        self.app
            .workspace_model
            .views
            .iter()
            .find(|view| view.scope == Scope::Channel(self.channel))
            .unwrap()
            .revision
    }

    /// Replaces the publisher so what the window asks next can be read.
    fn listen(&mut self) -> TestModelRequests {
        let (send, received) = test_model_channel();
        self.app.workspace_model_tx = send;
        received
    }

    /// A second project at its own directory, entered.
    fn enter_other_project(&mut self) -> tempfile::TempDir {
        let other = tempfile::tempdir().unwrap();
        let path = other.path().to_path_buf();
        self.app.sidebar_model.projects.push(SidebarProject::new(
            ProjectId::new(),
            RepositoryId::new(),
            "other".into(),
            path.clone(),
            vec![crate::sidebar::SidebarWorktree::from_durable(
                crate::model::WorktreeId::new(),
                path.clone(),
                Some("main".into()),
            )],
            Vec::new(),
        ));
        drop(self.app.select_worktree(path, false));
        assert_eq!(self.app.active_workspace.as_deref(), Some(other.path()));
        other
    }

    fn reopen_pane(&mut self) {
        drop(
            self.app
                .run_workspace_command(Command::ReopenPane, keyboard::Modifiers::empty()),
        );
    }

    fn saved(&self) -> SavedConversation {
        let card = self.app.card_state(self.card).unwrap();
        let CardKind::Chat(session) = &card.kind else {
            panic!("a saved conversation");
        };
        SavedConversation {
            card: self.card,
            title: card.title.clone(),
            session: session.clone(),
            open: false,
            updated_at_unix_ms: 1,
        }
    }

    /// The channel a conversation resumed without a channel of its own opened
    /// in: the main checkout's, made for it when there was none, which is
    /// never the channel it was closed in.
    fn resumed_in_checkout_channel(&self) -> &ProjectChannel {
        let channel = self.active_channel();
        assert_ne!(channel.id, self.channel);
        assert_eq!(channel.checkout, None);
        assert!(channel.cards.contains(&self.resumed().id));
        assert_eq!(
            self.app.active_workspace.as_deref(),
            Some(self.directory.path())
        );
        channel
    }

    /// The card on screen, which must be the conversation resumed again.
    fn resumed(&self) -> &CardState {
        let id = self.app.durable.focused.unwrap();
        assert_ne!(id, self.card, "a closed card is resumed as a new one");
        assert!(self.app.workspace.order().any(|card| card == id));
        let state = self.app.card_state(id).unwrap();
        let (CardKind::Chat(resumed), CardKind::Chat(original)) =
            (&state.kind, &self.app.card_state(self.card).unwrap().kind)
        else {
            panic!("a resumed conversation");
        };
        assert_eq!(resumed.launch, original.launch);
        state
    }

    /// The registry incarnation of the channel the window has entered.
    fn entered_home(&self) -> crate::workspace_model::ChannelIncarnation {
        let id = self
            .app
            .durable
            .active_channel
            .expect("a channel is entered");
        let channel = self.app.workspace_model.channel(id).unwrap();
        crate::workspace_model::ChannelIncarnation {
            registry: self.app.workspace_model.identity,
            channel: channel.id,
            creation_ordinal: channel.ordinal,
        }
    }

    fn active_channel(&self) -> &ProjectChannel {
        let id = self
            .app
            .durable
            .active_channel
            .expect("a channel is entered");
        self.app
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == id)
            .unwrap()
    }
}

/// Closing a channel's last card retires it, and reopening that card brings
/// the channel back under its name with the conversation in it, rather than
/// leaving the conversation in the worktree strip the window fell back to.
#[test]
fn reopening_the_last_card_of_a_retired_channel_brings_the_channel_back() {
    let mut fixture = fixture();
    fixture.close_card();
    let published = fixture.retire();

    fixture.reopen_pane();

    let resumed = fixture.resumed().clone();
    assert_eq!(resumed.title, TITLE, "the chat keeps its own name");
    let channel = fixture.active_channel().clone();
    assert_ne!(
        channel.id, fixture.channel,
        "a retired identity is never reused"
    );
    assert_eq!(channel.title, "Investigation");
    assert_eq!(
        channel.title_source,
        crate::model::ChannelTitleSource::Manual
    );
    assert_eq!(channel.project_id, fixture.project);
    assert_eq!(channel.cards, vec![resumed.id]);
    let created = std::iter::from_fn(|| published.try_recv().ok()).find_map(|edit| match edit {
        ModelEdit::CreateChannel {
            id,
            title,
            title_source,
            ..
        } if id == channel.id => Some((title, title_source)),
        _ => None,
    });
    assert_eq!(
        created,
        Some((
            "Investigation".into(),
            crate::model::ChannelTitleSource::Manual
        )),
        "every window learns the channel under the name it had"
    );
    assert!(fixture.app.recently_closed.is_empty());
    fixture.app.refresh_sidebar_channels();
    assert!(
        fixture
            .app
            .sidebar_model
            .project(fixture.project)
            .unwrap()
            .channels
            .iter()
            .any(|row| row.id == channel.id)
    );

    // Reopening again has nothing left to reopen and stays where it is.
    fixture.reopen_pane();
    assert_eq!(fixture.app.durable.active_channel, Some(channel.id));
    assert_eq!(fixture.app.durable.focused, Some(resumed.id));
}

/// A manual pane name belongs to the conversation that returns, even when its
/// channel has a different name and its provider reports a title after resume.
#[test]
fn shortcut_and_picker_preserve_manual_pane_names_after_retirement() {
    for picker in [false, true] {
        for manual in [false, true] {
            let mut fixture = fixture();
            fixture.app.settings_path = Some(fixture.directory.path().join("settings.toml"));
            fixture.app.settings_write_blocked = false;
            if manual {
                drop(
                    fixture
                        .app
                        .update_chrome(chrome_ui::Action::Rename(fixture.card)),
                );
                drop(
                    fixture
                        .app
                        .update_chrome(chrome_ui::Action::RenameChanged("Parser recovery".into())),
                );
                drop(fixture.app.update_chrome(chrome_ui::Action::RenameSubmit));
            }
            let saved = fixture.saved();
            fixture.close_card();
            // Keep the workspace connection open: a seed sent into a closed one
            // is refused until an explicit retry, and the successor must seed.
            let _requests = fixture.retire();
            let before_settings = fixture.app.settings_persistence.save_generation;
            if picker {
                drop(fixture.app.resume_saved_conversation(saved));
            } else {
                fixture.reopen_pane();
            }

            let resumed = fixture.resumed().clone();
            let channel = fixture.active_channel().clone();
            assert_ne!(channel.id, fixture.channel);
            assert_eq!(channel.title, "Investigation");
            assert_eq!(channel.cards, vec![resumed.id]);
            // The successor's empty view is acknowledged before its first
            // pane publication; exercise the production projection of it.
            fixture
                .app
                .shared_views
                .initialize(Scope::Channel(channel.id), Vec::new());
            fixture.app.publish_view_changes();
            let inserted = fixture
                .app
                .shared_views
                .pending_changes()
                .find_map(|(scope, change)| match change {
                    Change::Insert { pane, .. }
                        if *scope == Scope::Channel(channel.id) && pane.id == resumed.id =>
                    {
                        Some(pane.clone())
                    }
                    _ => None,
                })
                .expect("the first shared publication holds the resumed pane");
            assert_eq!(
                inserted.user_title.as_deref(),
                manual.then_some("Parser recovery")
            );
            if manual {
                // The name is published beside the conversation's own title.
                assert_eq!(inserted.title, "Explain the parser");
                assert!(fixture.app.settings_persistence.save_generation > before_settings);
                assert_eq!(
                    fixture
                        .app
                        .capture_settings_save()
                        .unwrap()
                        .view
                        .user_titles[&resumed.id],
                    "Parser recovery"
                );
            }

            let changed = fixture
                .app
                .apply_reported_title(resumed.id, "Original provider prompt".into());
            // The provider keeps the pane's own title current beneath a name.
            assert!(changed);
            let current = fixture.app.card_state(resumed.id).unwrap();
            assert_eq!(current.title, "Original provider prompt");
            if manual {
                assert_eq!(
                    fixture.app.chrome_ui.user_titles[&resumed.id],
                    "Parser recovery"
                );
                assert_eq!(fixture.app.card_display_title(current), "Parser recovery");
            } else {
                assert!(!fixture.app.chrome_ui.user_titles.contains_key(&resumed.id));
            }
        }
    }
}

/// The resume picker returns a conversation to the channel it was closed in,
/// and a second conversation closed in the same retired channel follows the
/// first to its revival instead of making another.
#[test]
fn resuming_from_the_picker_returns_to_the_revived_channel() {
    let mut fixture = fixture();
    let saved = fixture.saved();
    fixture.close_card();
    fixture.retire();

    drop(fixture.app.resume_saved_conversation(saved.clone()));
    let revived = fixture.active_channel().id;
    assert_ne!(revived, fixture.channel);
    assert_eq!(fixture.resumed().title, TITLE);

    // A second card closed in the old channel, known only by the closing.
    let mut other = fixture.app.card_state(fixture.card).unwrap().clone();
    other.id = CardId::new();
    let CardKind::Chat(session) = &mut other.kind else {
        unreachable!()
    };
    session.launch.session_id = Some("0b3c3f71-6a07-4c63-8f5a-2b8f8c1f9d8e".into());
    let other_saved = SavedConversation {
        card: other.id,
        session: session.clone(),
        ..saved
    };
    Arc::make_mut(&mut fixture.app.durable)
        .cards
        .push(other.clone());
    fixture
        .app
        .recently_closed
        .push((other, Some(WorkspaceDestination::Channel(fixture.channel))));
    let path = fixture.directory.path().to_path_buf();
    drop(fixture.app.select_worktree(path, false));
    let channels = fixture.app.durable.channels.len();
    drop(fixture.app.resume_saved_conversation(other_saved));
    assert_eq!(fixture.app.durable.active_channel, Some(revived));
    assert_eq!(fixture.app.durable.channels.len(), channels);
}

/// A channel the user deleted stays deleted: reopening a card that was closed
/// in it opens nothing, and resuming it from the picker opens it in its
/// checkout's channel, a new one its conversation names.
#[test]
fn a_deleted_channel_is_not_revived() {
    let mut fixture = fixture();
    let saved = fixture.saved();
    fixture.close_card();
    drop(
        fixture
            .app
            .handle_channel_ui(Action::Delete(fixture.channel)),
    );
    assert!(
        !fixture
            .app
            .durable
            .channels
            .iter()
            .any(|channel| channel.id == fixture.channel)
    );
    let channels = fixture.app.durable.channels.len();
    let cards = fixture.app.durable.cards.len();

    fixture.reopen_pane();
    assert_eq!(fixture.app.durable.channels.len(), channels);
    assert_eq!(fixture.app.durable.cards.len(), cards);

    drop(fixture.app.resume_saved_conversation(saved));
    assert_eq!(fixture.app.durable.channels.len(), channels + 1);
    assert_eq!(fixture.resumed_in_checkout_channel().title, "");
    assert_eq!(fixture.resumed().title, TITLE);
}

/// A local deletion's close can tombstone its open pane before the receipt
/// removes the channel. Once the registry forgets its retired view, the
/// conversation has no channel of its own to return to, so the saved picker
/// opens it where its checkout opens: the main checkout's channel the user
/// was last in.
#[test]
fn a_conversation_deleted_while_open_resumes_in_its_checkouts_channel() {
    let mut fixture = fixture();
    let saved = fixture.saved();
    let boundary = fixture
        .app
        .create_channel(fixture.project, "Boundary".into(), Default::default(), None)
        .unwrap();
    drop(
        fixture
            .app
            .handle_channel_ui(Action::Delete(fixture.channel)),
    );
    assert!(fixture.app.channel_ui.modal_open());
    drop(fixture.app.handle_channel_ui(Action::ConfirmDelete));
    let operation = fixture.app.channel_ui.close_operation(fixture.channel);
    assert!(!operation.is_nil());
    let view = &mut fixture.app.workspace_model.views[0];
    view.apply(&Change::Remove { id: fixture.card }).unwrap();
    view.revision += 1;
    drop(fixture.app.reconcile_shared_views());
    assert!(
        !fixture
            .app
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == fixture.channel)
            .unwrap()
            .cards
            .contains(&fixture.card)
    );
    assert!(
        !fixture
            .app
            .card_state(fixture.card)
            .unwrap()
            .existence
            .is_open()
    );
    drop(
        fixture
            .app
            .handle_channel_ui(Action::SessionsClosed(fixture.channel, operation, Ok(()))),
    );
    assert!(fixture.app.channel_ui.was_deleted(fixture.channel));
    // The complete registry snapshot also forgets its view, including any
    // possible retired origin. No provider close task is polled in this test.
    let mut model = fixture.app.workspace_model.clone();
    model
        .channels
        .retain(|channel| channel.id != fixture.channel);
    model
        .views
        .retain(|view| view.scope != Scope::Channel(fixture.channel));
    model.sequence += 1;
    drop(fixture.app.apply_workspace_model_update(
        super::super::workspace_model_sync::ModelUpdate::Read(model),
    ));
    assert!(
        !fixture
            .app
            .card_state(fixture.card)
            .unwrap()
            .existence
            .is_open()
    );
    assert!(fixture.app.recently_closed.is_empty());
    assert!(
        fixture
            .app
            .workspace_model
            .views
            .iter()
            .all(|view| view.scope != Scope::Channel(fixture.channel))
    );
    assert_eq!(
        fixture.app.closed_card_home(fixture.card),
        Some(ClosedCardHome::Strip)
    );
    drop(fixture.app.select_channel(boundary));
    let other = fixture.active_channel().clone();
    let cards = fixture.app.durable.cards.len();

    fixture.reopen_pane();

    assert_eq!(fixture.app.durable.cards.len(), cards);
    assert_eq!(fixture.active_channel(), &other);
    drop(fixture.app.resume_saved_conversation(saved));
    assert_eq!(fixture.app.durable.active_channel, Some(boundary));
    assert_eq!(
        fixture.app.active_workspace.as_deref(),
        Some(fixture.directory.path())
    );
    assert_eq!(fixture.app.durable.channels.len(), 1, "no channel is made");
    let resumed = fixture.resumed().clone();
    assert_eq!(resumed.title, TITLE);
    assert!(fixture.active_channel().cards.contains(&resumed.id));
    assert_eq!(fixture.active_channel().title, other.title);
    assert!(fixture.app.recently_closed.is_empty());
}

/// Reopened before the channel retires, the card returns to the same channel,
/// which then no longer retires, and its name reaches the shared view instead
/// of the provider's generic one.
#[test]
fn reopening_before_retirement_keeps_the_channel() {
    let mut fixture = fixture();
    fixture.close_card();
    let (send, published) = test_model_channel();
    fixture.app.workspace_model_tx = send;

    fixture.reopen_pane();

    assert_eq!(fixture.app.durable.active_channel, Some(fixture.channel));
    let resumed = fixture.resumed().clone();
    assert_eq!(fixture.active_channel().cards, vec![resumed.id]);
    assert!(fixture.app.channel_ui.retire_candidates.is_empty());
    fixture.app.workspace_model.views[0].panes.clear();
    fixture.app.workspace_model.views[0].revision = 8;
    fixture.app.retire_settled_empty_channels();
    assert!(
        retirements(&published).is_empty(),
        "a channel that took its card back is not retired"
    );

    let named = fixture
        .app
        .shared_views
        .pending_changes()
        .rev()
        .find_map(|(scope, change)| match change {
            Change::Insert { pane, .. } | Change::Update { pane, .. }
                if *scope == Scope::Channel(fixture.channel) && pane.id == resumed.id =>
            {
                Some(pane.title.clone())
            }
            _ => None,
        });
    assert_eq!(named.as_deref(), Some(TITLE));
}

#[test]
fn a_settled_empty_channel_waits_for_the_writable_workspace_to_retire() {
    let mut fixture = fixture();
    fixture.close_card();
    let app = &mut fixture.app;
    Arc::make_mut(&mut app.durable).workspace_model_identity = Some(fixture.home.registry);
    let (send, requests) = test_model_channel();
    app.workspace_model_tx = send;
    let mut writable = app.workspace_model.clone();
    let view = &mut writable.views[0];
    view.panes.clear();
    view.retired.push(fixture.card);
    view.revision = 8;
    writable.sequence += 1;
    app.set_workspace_reopening(Some(
        crate::app::shared_views::WorkspaceReopening::Unverified,
    ));
    app.workspace_model = writable.clone().into();
    app.retire_settled_empty_channels();
    assert!(requests.try_recv().is_err());
    assert!(app.channel_ui.retire_candidates.contains_key(&fixture.home));

    drop(
        app.apply_workspace_model_update(ModelUpdate::ConnectedClosed {
            model: writable,
            closed: Vec::new(),
            proof: None,
        }),
    );
    let retirements: Vec<_> = std::iter::from_fn(|| requests.try_recv().ok())
        .filter(|edit| matches!(edit, ModelEdit::RetireEmptyChannel { .. }))
        .collect();
    assert_eq!(
        retirements,
        vec![ModelEdit::RetireEmptyChannel {
            home: fixture.home,
            expected_view_revision: 8,
        }]
    );
}

/// An in-flight close is resolved before reopening publishes a pane. A
/// successful retirement recreates only after the old identity is gone.
#[test]
fn reopening_while_retirement_is_in_flight_waits_then_revives_the_channel() {
    let mut fixture = fixture();
    fixture.close_card();
    let published = fixture.send_retirement();
    let cards = fixture.app.durable.cards.len();

    fixture.reopen_pane();
    fixture.reopen_pane();

    assert_eq!(fixture.app.durable.channels.len(), 1);
    assert_eq!(fixture.app.durable.cards.len(), cards);
    assert_eq!(fixture.app.recently_closed.len(), 1);
    assert_eq!(
        fixture.app.channel_ui.reopening[&fixture.channel]
            .intents
            .len(),
        1
    );
    assert!(
        published.try_recv().is_err(),
        "no pane or replacement channel is published yet"
    );

    fixture.answer_retirement(true);

    let revived = fixture.active_channel().clone();
    assert_ne!(revived.id, fixture.channel);
    assert_eq!(fixture.app.durable.channels.len(), 1);
    assert_eq!(revived.cards, vec![fixture.resumed().id]);
    assert!(fixture.app.recently_closed.is_empty());
}

#[test]
fn a_retirement_receipt_waits_to_revive_its_pane_until_the_workspace_is_writable() {
    let mut fixture = fixture();
    Arc::make_mut(&mut fixture.app.durable).workspace_model_identity = Some(fixture.home.registry);
    fixture.close_card();
    let published = fixture.send_retirement();
    fixture.reopen_pane();
    fixture.app.set_workspace_reopening(Some(
        crate::app::shared_views::WorkspaceReopening::Unverified,
    ));
    fixture.answer_retirement(true);
    let sent = fixture.app.channel_ui.reopening[&fixture.channel].sent;
    drop(
        fixture
            .app
            .handle_channel_ui(Action::ReopenTimedOut(fixture.channel, sent)),
    );
    assert!(fixture.app.durable.channels.is_empty());
    assert_eq!(fixture.app.recently_closed.len(), 1);
    assert!(published.try_recv().is_err());

    let model = fixture.app.workspace_model.clone();
    drop(
        fixture
            .app
            .apply_workspace_model_update(ModelUpdate::ConnectedClosed {
                model,
                closed: Vec::new(),
                proof: None,
            }),
    );
    let revived = fixture.active_channel().id;
    assert_ne!(revived, fixture.channel);
    assert!(fixture.app.recently_closed.is_empty());
    drop(fixture.app.resume_workspace_channel_writes());
    assert_eq!(fixture.active_channel().id, revived);
    assert_eq!(fixture.app.durable.channels.len(), 1);
    let creates = std::iter::from_fn(|| published.try_recv().ok())
        .filter(|edit| matches!(edit, ModelEdit::CreateChannel { id, .. } if *id == revived))
        .count();
    assert_eq!(creates, 1);
}

#[test]
fn late_channel_close_success_keeps_the_delete_for_its_writable_registry() {
    let mut fixture = fixture();
    let id = fixture.channel;
    let app = &mut fixture.app;
    Arc::make_mut(&mut app.durable).workspace_model_identity = Some(fixture.home.registry);
    let (send, requests) = test_model_channel();
    app.workspace_model_tx = send;
    drop(app.delete_channel(id));
    let operation = app.channel_ui.closing[&id].operation;
    app.set_workspace_reopening(Some(
        crate::app::shared_views::WorkspaceReopening::Unverified,
    ));
    for _ in 0..2 {
        drop(app.handle_channel_ui(Action::SessionsClosed(id, operation, Ok(()))));
    }
    assert!(app.durable.channels.iter().any(|channel| channel.id == id));
    assert_eq!(app.channel_ui.closing[&id].operation, operation);
    assert!(
        !std::iter::from_fn(|| requests.try_recv().ok())
            .any(|edit| matches!(edit, ModelEdit::DeleteChannel { .. }))
    );

    let model = app.workspace_model.clone();
    drop(
        app.apply_workspace_model_update(ModelUpdate::ConnectedClosed {
            model,
            closed: Vec::new(),
            proof: None,
        }),
    );
    assert!(!app.channel_ui.closing.contains_key(&id));
    let deleted = test_server::channel_deleted(&app.workspace_model, id);
    drop(app.apply_workspace_model_update(deleted));
    assert!(!app.durable.channels.iter().any(|channel| channel.id == id));
    drop(app.resume_workspace_channel_writes());
    assert_eq!(
        std::iter::from_fn(|| requests.try_recv().ok())
            .filter(
                |edit| matches!(edit, ModelEdit::DeleteChannel { id: deleted } if *deleted == id)
            )
            .count(),
        1
    );
}

#[test]
fn a_channel_title_report_only_publishes_after_its_scope_is_writable() {
    let mut fixture = fixture();
    let id = fixture.channel;
    let card = fixture.card;
    let app = &mut fixture.app;
    let durable = Arc::make_mut(&mut app.durable);
    durable.workspace_model_identity = Some(fixture.home.registry);
    durable
        .channels
        .iter_mut()
        .find(|channel| channel.id == id)
        .unwrap()
        .title
        .clear();
    app.workspace_model
        .channels
        .iter_mut()
        .find(|channel| channel.id == id)
        .unwrap()
        .title
        .clear();
    let (send, requests) = test_model_channel();
    app.workspace_model_tx = send;
    app.set_workspace_reopening(Some(
        crate::app::shared_views::WorkspaceReopening::Unverified,
    ));
    assert!(!app.suggest_channel_title(
        card,
        "Earlier title".into(),
        crate::model::ChannelTitleSource::Prompt
    ));
    assert!(!app.suggest_channel_title(
        card,
        "Newest title".into(),
        crate::model::ChannelTitleSource::Prompt
    ));
    assert!(
        app.durable
            .channels
            .iter()
            .find(|channel| channel.id == id)
            .unwrap()
            .title
            .is_empty()
    );
    assert!(requests.try_recv().is_err());

    let model = app.workspace_model.clone();
    drop(
        app.apply_workspace_model_update(ModelUpdate::ConnectedClosed {
            model,
            closed: Vec::new(),
            proof: None,
        }),
    );
    drop(app.resume_workspace_channel_writes());
    let titles: Vec<_> = std::iter::from_fn(|| requests.try_recv().ok())
        .filter_map(|edit| match edit {
            ModelEdit::SuggestConversationTitle {
                id: channel, title, ..
            } if channel == id => Some(title),
            _ => None,
        })
        .collect();
    assert_eq!(titles, ["Newest title"]);
}

/// Work/history can keep an empty channel. Reopening before that answer must
/// preserve its exact home, so its existing Work relations stay connected.
#[test]
fn a_refused_in_flight_retirement_reopens_into_the_original_home() {
    let mut fixture = fixture();
    fixture.close_card();
    let published = fixture.send_retirement();

    fixture.reopen_pane();
    assert!(published.try_recv().is_err());
    fixture.answer_retirement(false);

    assert_eq!(fixture.app.durable.channels.len(), 1);
    assert_eq!(fixture.app.durable.active_channel, Some(fixture.channel));
    assert_eq!(fixture.entered_home(), fixture.home);
    assert_eq!(fixture.active_channel().cards, vec![fixture.resumed().id]);
    assert!(fixture.app.channel_ui.revived.is_empty());
    assert!(
        !std::iter::from_fn(|| published.try_recv().ok()).any(|edit| matches!(
            edit,
            ModelEdit::CreateChannel { .. } | ModelEdit::DeleteChannel { .. }
        ))
    );
}

#[test]
fn a_resume_picker_selection_waits_for_either_retirement_answer() {
    for retired in [false, true] {
        let mut fixture = fixture();
        let saved = fixture.saved();
        fixture.close_card();
        let _published = fixture.send_retirement();
        fixture.app.resume_ui.open = true;

        drop(fixture.app.resume_saved_conversation(saved));
        assert!(fixture.app.resume_ui.loading);
        assert!(fixture.app.resume_ui.open);
        assert_eq!(fixture.app.recently_closed.len(), 1);
        fixture.answer_retirement(retired);

        assert!(!fixture.app.resume_ui.loading);
        assert!(!fixture.app.resume_ui.open);
        assert_eq!(fixture.app.durable.channels.len(), 1);
        assert_eq!(fixture.active_channel().id == fixture.channel, !retired);
        assert_eq!(fixture.active_channel().cards, vec![fixture.resumed().id]);
    }
}

#[test]
fn a_deferred_reopen_refuses_another_request_and_remains_pending() {
    let mut fixture = fixture();
    fixture.close_card();
    let _published = fixture.send_retirement();
    fixture.reopen_pane();
    assert!(fixture.app.resume_ui.loading);

    let mut second = fixture.saved();
    second.card = CardId::new();
    second.title = "Second conversation".into();
    second.session.launch.session_id = Some("5aec1039-41d2-4f85-88e8-8240e123811a".into());
    let mut closed = fixture.app.card_state(fixture.card).unwrap().clone();
    closed.id = second.card;
    closed.title.clone_from(&second.title);
    closed.kind = CardKind::Chat(second.session.clone());
    fixture
        .app
        .recently_closed
        .push((closed, Some(WorkspaceDestination::Channel(fixture.channel))));

    let refusal = TransientNotice::error(
        Raised::Asked,
        "A chat is already opening. Wait for it to open, then try again.",
    )
    .with_key(NoticeKey::Wait(Wait::Resume));
    fixture.reopen_pane();
    assert_eq!(fixture.app.status.take(), Some(refusal.clone()));
    assert_eq!(fixture.app.recently_closed.len(), 2);

    // Opening the picker must not invalidate the pending retirement reply.
    drop(
        fixture
            .app
            .update_resume(super::super::resume_ui::Action::Open),
    );
    assert_eq!(fixture.app.status.take(), Some(refusal));
    assert!(!fixture.app.resume_ui.open);
    assert!(fixture.app.resume_ui.loading);

    fixture.answer_retirement(false);
    assert_eq!(fixture.resumed().title, TITLE);
    assert!(!fixture.app.resume_ui.loading);
    assert_eq!(fixture.app.recently_closed.len(), 1);
    assert_eq!(fixture.app.recently_closed[0].0.id, second.card);

    fixture.reopen_pane();
    assert!(fixture.app.recently_closed.is_empty());
    assert_eq!(
        fixture
            .app
            .card_state(fixture.app.workspace.focused().unwrap())
            .unwrap()
            .title,
        second.title
    );
}

#[test]
fn a_non_chat_reopen_waits_for_either_retirement_answer() {
    for retired in [false, true] {
        let mut fixture = fixture();
        let kind = CardKind::Repository(crate::model::RepositoryView {
            project: fixture.project,
            repository: fixture.directory.path().into(),
            worktree: fixture.directory.path().into(),
            selected_file: None,
            reveal: None,
        });
        fixture.app.card_state_mut(fixture.card).unwrap().kind = kind.clone();
        fixture.app.workspace_model.views[0].panes[0].kind = kind;
        fixture.close_card();
        let published = fixture.send_retirement();
        let cards = fixture.app.durable.cards.len();

        fixture.reopen_pane();
        assert_eq!(fixture.app.durable.cards.len(), cards);
        assert_eq!(fixture.app.recently_closed.len(), 1);
        assert!(published.try_recv().is_err());
        fixture.answer_retirement(retired);

        let channel = fixture.active_channel();
        assert_eq!(channel.id == fixture.channel, !retired);
        assert_eq!(fixture.app.durable.channels.len(), 1);
        assert_eq!(channel.cards.len(), 1);
        assert_ne!(channel.cards[0], fixture.card);
        assert!(matches!(
            fixture.app.card_state(channel.cards[0]).unwrap().kind,
            CardKind::Repository(_)
        ));
        assert!(fixture.app.recently_closed.is_empty());
    }
}

#[test]
fn a_definitively_failed_retirement_keeps_reopen_available_for_retry() {
    let mut fixture = fixture();
    fixture.close_card();
    let _published = fixture.send_retirement();
    fixture.reopen_pane();
    drop(fixture.app.apply_workspace_model_update(
        super::super::workspace_model_sync::ModelUpdate::RetirementFailed {
            channel: fixture.channel,
            error: "The channel changed".into(),
        },
    ));

    assert!(!fixture.app.resume_ui.loading);
    assert_eq!(fixture.app.recently_closed.len(), 1);
    assert_eq!(fixture.app.durable.channels.len(), 1);
    fixture.reopen_pane();
    assert_eq!(fixture.entered_home(), fixture.home);
    assert_eq!(fixture.active_channel().cards, vec![fixture.resumed().id]);
}

#[test]
fn cancelling_the_picker_abandons_a_deferred_resume() {
    let mut fixture = fixture();
    let saved = fixture.saved();
    fixture.close_card();
    let _published = fixture.send_retirement();
    fixture.app.resume_ui.open = true;
    drop(fixture.app.resume_saved_conversation(saved));
    let cards = fixture.app.durable.cards.len();
    drop(
        fixture
            .app
            .update_resume(super::super::resume_ui::Action::Close),
    );

    fixture.answer_retirement(false);

    assert_eq!(fixture.app.durable.cards.len(), cards);
    assert_eq!(fixture.app.recently_closed.len(), 1);
    assert!(!fixture.app.resume_ui.loading);
}

#[test]
fn selecting_the_same_conversation_after_cancelling_replaces_the_pending_intent() {
    for retired in [false, true] {
        let mut fixture = fixture();
        let saved = fixture.saved();
        fixture.close_card();
        let _published = fixture.send_retirement();
        fixture.app.resume_ui.open = true;
        drop(fixture.app.resume_saved_conversation(saved.clone()));
        drop(
            fixture
                .app
                .update_resume(super::super::resume_ui::Action::Close),
        );
        fixture.app.resume_ui.open = true;
        drop(fixture.app.resume_saved_conversation(saved));
        assert!(fixture.app.resume_ui.loading);

        fixture.answer_retirement(retired);

        assert!(!fixture.app.resume_ui.loading);
        assert!(!fixture.app.resume_ui.open);
        assert_eq!(fixture.app.durable.channels.len(), 1);
        assert_eq!(fixture.active_channel().cards, vec![fixture.resumed().id]);
    }
}

/// Time alone does not prove a queued retirement was cancelled. Timeout gives
/// control back without losing the selection or racing a late successful close.
#[test]
fn an_unanswered_retirement_fails_reopen_without_guessing_its_outcome() {
    let mut fixture = fixture();
    fixture.close_card();
    let _published = fixture.send_retirement();
    fixture.reopen_pane();
    let sent = fixture.app.channel_ui.reopening[&fixture.channel].sent;
    let cards = fixture.app.durable.cards.len();

    fixture.app.resume_ui.open = true;
    drop(
        fixture
            .app
            .update(Message::ChannelUi(Action::ReopenTimedOut(
                fixture.channel,
                sent,
            ))),
    );
    assert!(!fixture.app.resume_ui.loading);
    assert_eq!(fixture.app.recently_closed.len(), 1);
    assert!(fixture.app.channel_ui.reopening.is_empty());
    assert!(
        fixture
            .app
            .channel_ui
            .retiring
            .contains_key(&fixture.channel)
    );
    assert!(
        fixture
            .app
            .resume_ui
            .error
            .as_deref()
            .unwrap()
            .contains("try reopening again")
    );

    fixture.answer_retirement(true);
    assert_eq!(fixture.app.durable.cards.len(), cards);
    assert!(fixture.app.durable.channels.is_empty());
    // The picker still shows the timeout and can be dismissed before the
    // shortcut is used again; shortcuts do not act behind an open modal.
    drop(
        fixture
            .app
            .update_resume(super::super::resume_ui::Action::Close),
    );
    fixture.reopen_pane();
    assert_ne!(fixture.active_channel().id, fixture.channel);
    assert_eq!(fixture.active_channel().cards, vec![fixture.resumed().id]);
}

#[test]
fn an_explicit_peer_deletion_during_retirement_is_final() {
    for picker in [false, true] {
        let mut fixture = fixture();
        let saved = fixture.saved();
        fixture.close_card();
        let _published = fixture.send_retirement();
        if picker {
            drop(fixture.app.resume_saved_conversation(saved));
        }
        let sequence = fixture.app.workspace_model.sequence + 1;
        let deletion = fixture.peer_deletion(sequence);
        drop(fixture.app.apply_workspace_model_update(deletion));
        let cards = fixture.app.durable.cards.len();
        fixture.reopen_pane();
        assert!(fixture.app.channel_ui.emptied.is_empty());
        let survivors = if picker {
            assert_eq!(fixture.resumed().title, TITLE);
            vec![fixture.resumed_in_checkout_channel().id]
        } else {
            assert_eq!(fixture.app.durable.cards.len(), cards);
            Vec::new()
        };
        let channels = |fixture: &Fixture| {
            fixture
                .app
                .durable
                .channels
                .iter()
                .map(|channel| channel.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(channels(&fixture), survivors);
        // A late answer cannot restore privilege revoked by the deletion.
        fixture.answer_retirement(true);
        assert_eq!(channels(&fixture), survivors);
    }
}

#[test]
fn an_explicit_peer_deletion_overtaken_by_its_snapshot_stays_final() {
    let mut fixture = fixture();
    let saved = fixture.saved();
    fixture.close_card();
    let _published = fixture.send_retirement();
    let sequence = fixture.app.workspace_model.sequence + 1;
    let deletion = fixture.peer_deletion(sequence);
    let mut model = fixture.app.workspace_model.clone();
    model.channels.clear();
    model.views.clear();
    model.sequence = sequence + 1;
    drop(fixture.app.apply_workspace_model_update(
        super::super::workspace_model_sync::ModelUpdate::Read(model),
    ));
    drop(fixture.app.apply_workspace_model_update(deletion));

    fixture.reopen_pane();
    assert!(fixture.app.durable.channels.is_empty());
    drop(fixture.app.resume_saved_conversation(saved));
    assert_eq!(fixture.app.durable.channels.len(), 1);
    fixture.resumed_in_checkout_channel();
    assert_eq!(fixture.resumed().title, TITLE);
}

#[test]
fn an_explicit_peer_deletion_severs_a_revival_created_before_its_edge() {
    let mut fixture = fixture();
    let saved = fixture.saved();
    let mut another = saved.clone();
    another.card = CardId::new();
    another.session.launch.session_id = Some("5aec1039-41d2-4f85-88e8-8240e123811a".into());
    fixture.close_card();
    let mut other_card = fixture.app.card_state(fixture.card).unwrap().clone();
    other_card.id = another.card;
    other_card.kind = CardKind::Chat(another.session.clone());
    fixture.app.recently_closed.push((
        other_card,
        Some(WorkspaceDestination::Channel(fixture.channel)),
    ));
    let _published = fixture.send_retirement();
    let sequence = fixture.app.workspace_model.sequence + 1;
    let deletion = fixture.peer_deletion(sequence);
    let mut model = fixture.app.workspace_model.clone();
    model.channels.clear();
    model.views.clear();
    model.sequence = sequence + 1;
    drop(fixture.app.apply_workspace_model_update(
        super::super::workspace_model_sync::ModelUpdate::Read(model),
    ));
    drop(fixture.app.resume_saved_conversation(saved));
    let revived = fixture.active_channel().clone();
    assert_ne!(revived.id, fixture.channel);

    // A no-op response to our own retirement cleanup can arrive first.
    let own_receipt = test_server::published(
        ModelEdit::DeleteChannel {
            id: fixture.channel,
        }
        .into(),
        EditReceipt {
            identity: fixture.app.workspace_model.identity,
            sequence,
            effects: EditEffects {
                removed_channels: vec![fixture.channel],
                ..Default::default()
            },
        },
        vec![],
    );
    drop(fixture.app.apply_workspace_model_update(own_receipt));
    assert!(
        fixture
            .app
            .channel_ui
            .revived
            .contains_key(&fixture.channel),
        "our own stale deletion receipt must leave the revival intact"
    );

    drop(fixture.app.apply_workspace_model_update(deletion));
    // Another channel in the same checkout is where the user is, so the
    // conversation opens there unless the severed revival still claims it.
    let boundary = fixture
        .app
        .create_channel(fixture.project, "Boundary".into(), Default::default(), None)
        .unwrap();
    drop(fixture.app.select_channel(boundary));
    drop(fixture.app.resume_saved_conversation(another));

    assert_eq!(fixture.app.durable.channels.len(), 2);
    let kept = |id| {
        fixture
            .app
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == id)
            .unwrap()
    };
    assert_eq!(kept(revived.id).cards, revived.cards);
    assert_eq!(fixture.app.durable.active_channel, Some(boundary));
    assert!(
        kept(boundary)
            .cards
            .contains(&fixture.app.durable.focused.unwrap())
    );
    assert!(
        !fixture
            .app
            .channel_ui
            .revived
            .contains_key(&fixture.channel)
    );
}

/// After a restart forgets which scope a card closed from, the registry's
/// view still records which channel removed it.
#[test]
fn a_shared_view_names_the_channel_a_card_was_removed_from() {
    let mut fixture = fixture();
    let saved = fixture.saved();
    fixture.close_card();
    fixture.app.recently_closed.clear();
    fixture.app.workspace_model.views[0].panes.clear();
    fixture.app.workspace_model.views[0]
        .retired
        .push(fixture.card);
    let path = fixture.directory.path().to_path_buf();
    drop(fixture.app.select_worktree(path.clone(), false));
    assert_eq!(fixture.app.durable.active_channel, None);

    drop(fixture.app.resume_saved_conversation(saved.clone()));
    assert_eq!(fixture.app.durable.active_channel, Some(fixture.channel));

    // A pane that moved between views was removed from each it left, which
    // names no single one; the conversation then opens where its checkout
    // opens, here the main checkout's channel the user is in.
    let mut fixture = self::fixture();
    let saved = SavedConversation {
        card: fixture.card,
        ..fixture.saved()
    };
    fixture.close_card();
    fixture.app.recently_closed.clear();
    fixture.app.workspace_model.views[0]
        .retired
        .push(fixture.card);
    fixture.app.workspace_model.views.push(View {
        scope: Scope::Worktree {
            repository: fixture.directory.path().into(),
            path: fixture.directory.path().into(),
        },
        revision: 1,
        panes: vec![],
        retired: vec![fixture.card],
        chat_pane_successions: Vec::new(),
    });
    let boundary = fixture
        .app
        .create_channel(fixture.project, "Boundary".into(), Default::default(), None)
        .unwrap();
    drop(fixture.app.select_channel(boundary));
    let other = fixture.active_channel().clone();
    assert_eq!(
        fixture.app.closed_card_home(fixture.card),
        Some(ClosedCardHome::Strip)
    );
    drop(fixture.app.resume_saved_conversation(saved));
    assert_eq!(fixture.app.durable.active_channel, Some(other.id));
    assert_eq!(fixture.resumed_in_checkout_channel().title, other.title);
}

/// A conversation this window never saw close, resumed from a channel in its
/// own directory, opens in that channel; one from elsewhere opens in its own
/// worktree.
#[test]
fn an_unknown_conversation_opens_in_the_channel_it_was_resumed_from() {
    let mut fixture = fixture();
    let found = SavedConversation {
        card: CardId::new(),
        ..fixture.saved()
    };
    drop(fixture.app.resume_saved_conversation(found.clone()));
    assert_eq!(fixture.app.durable.active_channel, Some(fixture.channel));
    let resumed = fixture.app.durable.focused.unwrap();
    assert!(fixture.active_channel().cards.contains(&resumed));

    let elsewhere = tempfile::tempdir().unwrap();
    let elsewhere_path = elsewhere.path().canonicalize().unwrap();
    let mut found = SavedConversation {
        card: CardId::new(),
        ..found
    };
    found.session.launch.session_id = Some("6c0d1f1e-7d84-4a8f-9f61-2f0a3b2c1d4e".into());
    found.session.launch.recipe.working_directory = elsewhere_path.as_path().into();
    drop(fixture.app.resume_saved_conversation(found));
    assert_eq!(fixture.app.durable.active_channel, None);
    assert_eq!(
        fixture.app.active_workspace.as_deref(),
        Some(elsewhere_path.as_path())
    );
}

/// The registry's answer arrives as soon as it decides: a kept channel is
/// entered again at once, rather than duplicated while the window would
/// otherwise still be waiting to learn whether it retired.
#[test]
fn a_kept_channel_answered_at_once_is_not_duplicated() {
    let mut fixture = fixture();
    fixture.close_card();
    let _published = fixture.send_retirement();
    fixture.answer_retirement(false);
    assert_eq!(fixture.app.durable.channels.len(), 1);

    fixture.reopen_pane();

    assert_eq!(fixture.app.durable.active_channel, Some(fixture.channel));
    assert_eq!(fixture.app.durable.channels.len(), 1);
    assert_eq!(fixture.active_channel().cards, vec![fixture.resumed().id]);
}

/// A channel deleted in another window, which this one learns only as its
/// absence, stays deleted, just as one deleted here does.
#[test]
fn a_channel_deleted_elsewhere_is_not_revived() {
    let mut fixture = fixture();
    let saved = fixture.saved();
    fixture.close_card();
    let channel = fixture.channel;
    fixture
        .app
        .workspace_model
        .channels
        .retain(|shared| shared.id != channel);
    fixture
        .app
        .workspace_model
        .views
        .retain(|view| view.scope != Scope::Channel(channel));
    drop(
        fixture
            .app
            .retire_peer_channel(channel, Vec::new(), Removal::Elsewhere),
    );
    assert!(fixture.app.durable.channels.is_empty());
    let cards = fixture.app.durable.cards.len();

    fixture.reopen_pane();
    assert!(fixture.app.durable.channels.is_empty());
    assert_eq!(fixture.app.durable.cards.len(), cards);

    drop(fixture.app.resume_saved_conversation(saved));
    assert_eq!(fixture.app.durable.channels.len(), 1);
    fixture.resumed_in_checkout_channel();
    assert_eq!(fixture.resumed().title, TITLE);
}

/// Reopening brings back the pane this window closed last wherever the window
/// is by then: closing a channel's last pane leaves the channel, and undoing
/// that has to work from where it lands.
#[test]
fn reopening_from_another_project_or_channel_revives_the_retired_channel() {
    let mut fixture = fixture();
    fixture.close_card();
    fixture.retire();
    let _other = fixture.enter_other_project();
    fixture.reopen_pane();
    assert_eq!(fixture.active_channel().title, "Investigation");

    let mut fixture = self::fixture();
    fixture.close_card();
    fixture.retire();
    let path = fixture.directory.path().to_path_buf();
    drop(fixture.app.select_worktree(path, false));
    let other = fixture
        .app
        .create_channel(fixture.project, "Other".into(), Default::default(), None)
        .unwrap();
    drop(fixture.app.select_channel(other));
    assert_eq!(fixture.app.durable.active_channel, Some(other));
    fixture.reopen_pane();
    assert_eq!(fixture.active_channel().title, "Investigation");
}

/// A pane that reopens outside the window leaves nothing to bring a channel
/// back for, so a revival made for it is retired again and remains available
/// to the next card closed in that channel.
#[test]
fn a_pane_reopened_outside_the_window_does_not_leave_an_empty_channel() {
    let mut fixture = fixture();
    #[cfg(target_os = "linux")]
    let _ = fixture
        .app
        .browser_factory_unavailable(crate::capability::BrowserUnavailable::HostUnavailable);
    let saved = fixture.saved();
    let mut browser = fixture.app.card_state(fixture.card).unwrap().clone();
    browser.id = CardId::new();
    let url = url::Url::parse("https://example.com/").unwrap();
    browser.kind = CardKind::Browser(crate::model::BrowserSession {
        id: crate::model::BrowserId::new(),
        current_url: url.clone(),
        history: vec![url],
        history_index: 0,
        scroll_x: 0.0,
        scroll_y: 0.0,
        fidelity: crate::model::BrowserRestoreFidelity::HistoryAndScroll,
    });
    fixture.close_card();
    fixture.retire();
    fixture.app.recently_closed.push((
        browser,
        Some(WorkspaceDestination::Channel(fixture.channel)),
    ));

    let path = fixture.directory.path().to_path_buf();
    fixture.reopen_pane();

    assert_eq!(fixture.app.recently_closed.len(), 1);
    assert_eq!(
        fixture.app.active_workspace.as_deref(),
        Some(path.as_path())
    );
    assert!(
        fixture
            .app
            .durable
            .channels
            .iter()
            .all(|channel| channel.cards.is_empty()
                && Some(channel.id) != fixture.app.durable.active_channel),
        "no empty revival stays entered"
    );

    // The conversation closed before it still brings the channel back.
    drop(fixture.app.resume_saved_conversation(saved));
    assert_eq!(fixture.active_channel().title, "Investigation");
    assert_eq!(fixture.active_channel().cards, vec![fixture.resumed().id]);
}

/// Another window's edit can reach this one before the registry's answer,
/// so the answer can carry an older model sequence than the window holds.
/// The answer still settles the retirement, and the card reopens into a
/// revival rather than into the channel the registry already deleted.
#[test]
fn a_retirement_answered_behind_newer_metadata_still_retires_the_channel() {
    let mut fixture = fixture();
    fixture.close_card();
    let _published = fixture.send_retirement();
    let answered = fixture
        .app
        .workspace_model
        .sequence
        .max(fixture.app.shared_views.snapshot_sequence)
        + 1;
    let project = crate::workspace_model::ModelProject {
        repository: fixture.directory.path().join("another/.git"),
        name: "Another project".into(),
        kind: Default::default(),
        ordinal: 2,
    };
    let edge = test_server::observed(
        &fixture.app.workspace_model,
        answered + 1,
        ModelEdit::OpenProject {
            repository: project.repository.clone(),
            name: project.name.clone(),
            kind: project.kind,
        },
        EditEffects {
            projects: vec![project],
            ..EditEffects::default()
        },
    );
    drop(fixture.app.apply_workspace_model_update(edge));

    fixture.answer_retirement_at(true, answered);

    assert!(fixture.app.durable.channels.is_empty());
    assert!(
        fixture
            .app
            .workspace_model
            .channel(fixture.channel)
            .is_none()
    );
    fixture.reopen_pane();
    let revived = fixture.active_channel().clone();
    assert_ne!(revived.id, fixture.channel);
    assert_eq!(revived.title, "Investigation");
    assert_eq!(revived.cards, vec![fixture.resumed().id]);
}

/// The registry forgets a channel's automatic name when its conversation
/// leaves. Once it holds the pane that came back, the channel gets the name
/// back, whether the conversation reconnects or not, and only once.
#[test]
fn a_channel_named_from_its_conversation_gets_the_name_back() {
    let mut fixture = fixture();
    let source = crate::model::ChannelTitleSource::Prompt;
    Arc::make_mut(&mut fixture.app.durable).channels[0].title_source = source;
    fixture.app.workspace_model.channels[0].title_source = source;
    fixture.close_card();
    let published = fixture.retire();
    fixture.reopen_pane();
    let revived = fixture.active_channel().id;
    let resumed = fixture.resumed().id;

    // The registry has the revived channel, unnamed now that a conversation
    // arrived in it, and the conversation that arrived.
    let mut model = fixture.app.workspace_model.clone();
    model.channels.retain(|shared| shared.id != revived);
    model.channels.push(ModelChannel {
        id: revived,
        repository: fixture.directory.path().into(),
        title: String::new(),
        title_source: source,
        ordinal: 9,
        checkout: None,
        internal: false,
        agent_title: None,
    });
    model.views.push(View {
        scope: Scope::Channel(revived),
        revision: 3,
        panes: vec![Pane::from_card(fixture.app.card_state(resumed).unwrap(), None).unwrap()],
        retired: vec![],
        chat_pane_successions: Vec::new(),
    });
    model.sequence = model
        .sequence
        .max(fixture.app.shared_views.snapshot_sequence)
        + 1;
    drop(fixture.app.apply_workspace_model_update(
        super::super::workspace_model_sync::ModelUpdate::Read(model),
    ));

    assert_eq!(fixture.active_channel().title, "Investigation");
    assert!(
        std::iter::from_fn(|| published.try_recv().ok()).any(|edit| edit
            == ModelEdit::SuggestChannelTitle {
                id: revived,
                title: "Investigation".into(),
                source,
            }),
        "every window learns the name back"
    );

    // A name the channel takes later is its own to keep.
    Arc::make_mut(&mut fixture.app.durable)
        .channels
        .iter_mut()
        .find(|channel| channel.id == revived)
        .unwrap()
        .title = "Later".into();
    fixture.app.restore_channel_names();
    assert!(published.try_recv().is_err());
}

fn retirements(received: &TestModelRequests) -> Vec<ModelEdit> {
    std::iter::from_fn(|| received.try_recv().ok())
        .filter(|edit| {
            matches!(
                edit,
                ModelEdit::RetireEmptyChannel { .. } | ModelEdit::RetireUnnamedChannel { .. }
            )
        })
        .collect()
}

/// A channel emptied without one of its cards closing here stays until the
/// person leaves it, and then retires as closing its last card would have:
/// under the registry's settled revision, and revivable from its cards.
#[test]
fn leaving_a_channel_emptied_elsewhere_retires_it() {
    let mut fixture = fixture();
    fixture.title_by_conversation();
    fixture.empty_from_elsewhere();
    assert!(
        fixture
            .app
            .durable
            .channels
            .iter()
            .any(|row| row.id == fixture.channel),
        "nothing retires it while it is on screen"
    );
    let received = fixture.listen();

    fixture.enter_other_project();

    let edits = retirements(&received);
    assert_eq!(
        edits,
        [ModelEdit::RetireUnnamedChannel {
            home: fixture.home,
            expected_view_revision: fixture.view_revision(),
        }]
    );
    fixture.sent_retirement = edits.into_iter().next();
    fixture.answer_retirement(true);
    assert!(
        !fixture
            .app
            .durable
            .channels
            .iter()
            .any(|row| row.id == fixture.channel)
    );
    assert!(matches!(
        fixture.app.closed_channel_home(fixture.channel),
        Some(ClosedCardHome::Retired(id)) if id == fixture.channel
    ));
}

#[test]
fn the_retirement_receipt_keeps_a_peer_name_the_window_has_not_seen() {
    let mut fixture = fixture();
    fixture.title_by_conversation();
    fixture.empty_from_elsewhere();
    let revision = fixture.view_revision();
    let received = fixture.listen();
    fixture.enter_other_project();

    let [edit]: [ModelEdit; 1] = retirements(&received).try_into().unwrap();
    assert_eq!(
        edit,
        ModelEdit::RetireUnnamedChannel {
            home: fixture.home,
            expected_view_revision: revision,
        }
    );
    assert!(
        fixture
            .app
            .channel_ui
            .retiring
            .contains_key(&fixture.channel)
    );
    assert!(!fixture.app.channel_is_named(fixture.channel));

    // The daemon returns the row it kept because a peer renamed it. The
    // rename advanced the model sequence but left the view revision alone.
    let mut renamed = fixture
        .app
        .workspace_model
        .channel(fixture.channel)
        .unwrap()
        .clone();
    renamed.title = "Keep the investigation".into();
    renamed.title_source = crate::model::ChannelTitleSource::Manual;
    let receipt = test_server::published(
        edit.into(),
        EditReceipt {
            identity: fixture.home.registry,
            sequence: fixture.app.workspace_model.sequence + 1,
            effects: EditEffects {
                channels: vec![renamed.clone()],
                ..EditEffects::default()
            },
        },
        vec![],
    );
    drop(fixture.app.apply_workspace_model_update(receipt));

    assert!(
        !fixture
            .app
            .channel_ui
            .retiring
            .contains_key(&fixture.channel)
    );
    assert!(fixture.app.channel_is_named(fixture.channel));
    assert_eq!(
        fixture.app.workspace_model.channel(fixture.channel),
        Some(&renamed)
    );
    assert_eq!(fixture.view_revision(), revision);
    fixture.app.retire_left_channel(Some(fixture.channel));
    assert!(retirements(&received).is_empty());
}

/// Leaving a channel never retires what it still holds: an open card of its
/// own, a pane in its shared view, or an agent placed there that no window
/// has shown yet. An agent whose pane was closed there holds nothing.
#[test]
fn leaving_a_channel_keeps_one_holding_work_or_recovery_evidence() {
    // Its own saved conversation, still open.
    let mut held = fixture();
    let received = held.listen();
    held.enter_other_project();
    assert!(retirements(&received).is_empty());
    assert!(held.app.channel_ui.retire_candidates.is_empty());

    // A saved pane the registry holds that this window never attached.
    let mut unattached = fixture();
    unattached.title_by_conversation();
    let pane = unattached.app.workspace_model.views[0].panes[0].clone();
    unattached.empty_from_elsewhere();
    unattached.app.workspace_model.views[0].panes.push(Pane {
        id: CardId::new(),
        ..pane
    });
    let received = unattached.listen();
    unattached.enter_other_project();
    assert!(retirements(&received).is_empty());

    // A detached agent waiting to be shown here, and then one whose pane
    // was closed here.
    for closed_here in [false, true] {
        let mut detached = fixture();
        detached.title_by_conversation();
        detached.empty_from_elsewhere();
        let agent = crate::agent_execution::Agent::fixture_placed_in(detached.channel);
        if closed_here {
            detached.app.workspace_model.views[0]
                .retired
                .push(CardId::from_uuid(agent.id.as_uuid()));
        }
        detached.app.workspace_model.agents.push(agent);
        let received = detached.listen();
        detached.enter_other_project();
        assert_eq!(
            retirements(&received).len(),
            usize::from(closed_here),
            "closed here: {closed_here}"
        );
    }
}

/// A name is something the person put in a channel, so neither leaving it
/// nor the startup sweep retires a named channel, however empty: one renamed
/// here, even while a model the registry sent before the rename still shows
/// the old title, or one made with its name. Closing its last card still
/// retires it, as before. An untitled one has no name to keep.
#[test]
fn leaving_a_named_channel_keeps_it() {
    use super::super::chrome_ui::Action as Chrome;
    let mut renamed = fixture();
    renamed.title_by_conversation();
    let channel = renamed.channel;
    // The rename is queued for the registry, which is what it waits on.
    let received = renamed.listen();
    for action in [
        Chrome::RenameChannel(channel),
        Chrome::RenameChanged("Release notes".into()),
        Chrome::RenameSubmit,
    ] {
        drop(renamed.app.update_chrome(action));
    }
    // The registry has not answered the rename, so the model it sends with
    // the pane's removal still carries the title the conversation gave.
    renamed.empty_from_elsewhere();
    assert_eq!(
        renamed.active_channel().title_source,
        crate::model::ChannelTitleSource::Prompt
    );
    renamed.enter_other_project();
    renamed.app.allow_empty_channel_sweep();
    assert!(retirements(&received).is_empty());
    assert!(renamed.app.channel_ui.retire_candidates.is_empty());
    assert!(
        renamed
            .app
            .durable
            .channels
            .iter()
            .any(|row| row.id == channel),
        "the renamed channel stays"
    );

    // Named when it was made, as `channel spawn --title` does.
    let mut made_named = fixture();
    made_named.empty_from_elsewhere();
    let received = made_named.listen();
    made_named.enter_other_project();
    made_named.app.allow_empty_channel_sweep();
    assert!(retirements(&received).is_empty());

    // Never given a title.
    let mut untitled = fixture();
    for row in &mut Arc::make_mut(&mut untitled.app.durable).channels {
        row.title.clear();
    }
    for row in &mut untitled.app.workspace_model.channels {
        row.title.clear();
    }
    untitled.empty_from_elsewhere();
    let received = untitled.listen();
    untitled.enter_other_project();
    assert_eq!(retirements(&received).len(), 1);
}

/// After this window's restore, the channels it is not showing that hold
/// nothing retire once, under their settled revision. The one on screen
/// stays, and nothing is swept before the restore allows it.
#[test]
fn the_startup_sweep_retires_empty_channels_off_screen_once() {
    let mut swept = fixture();
    swept.title_by_conversation();
    swept.enter_other_project();
    swept.empty_from_elsewhere();
    let received = swept.listen();
    swept.app.sweep_empty_channels();
    assert!(
        retirements(&received).is_empty(),
        "a restore not yet verified sweeps nothing"
    );

    swept.app.allow_empty_channel_sweep();
    let edits = retirements(&received);
    assert_eq!(
        edits,
        [ModelEdit::RetireUnnamedChannel {
            home: swept.home,
            expected_view_revision: swept.view_revision(),
        }]
    );
    swept.sent_retirement = edits.into_iter().next();
    swept.answer_retirement(false);
    swept.app.allow_empty_channel_sweep();
    swept.app.sweep_empty_channels();
    assert!(retirements(&received).is_empty(), "the sweep runs once");

    // The channel on screen is not swept, however empty.
    let mut shown = fixture();
    shown.title_by_conversation();
    shown.empty_from_elsewhere();
    let received = shown.listen();
    shown.app.allow_empty_channel_sweep();
    assert!(retirements(&received).is_empty());
    assert_eq!(shown.app.durable.active_channel, Some(shown.channel));

    // A restore that left a session unattached keeps its channel for recovery.
    let mut detached = fixture();
    detached.title_by_conversation();
    detached.enter_other_project();
    detached.empty_from_elsewhere();
    detached
        .app
        .workspace_model
        .agents
        .push(crate::agent_execution::Agent::fixture_placed_in(
            detached.channel,
        ));
    let received = detached.listen();
    detached.app.allow_empty_channel_sweep();
    assert!(retirements(&received).is_empty());
    assert!(detached.app.channel_ui.retire_candidates.is_empty());
}

/// The reported path: the channel's last card to close was a conversation
/// never sent, which publishes no view edit. Its close captured the channel,
/// but only a view edit's answer asked the registry to retire it, so the
/// channel stayed empty, showing only "New conversation", until deleted.
#[test]
fn closing_an_unsent_last_conversation_retires_the_channel_without_a_view_edit() {
    let mut fixture = fixture_with(true);
    let unsent = fixture.unsent.unwrap();
    assert!(fixture.app.workspace.order().any(|id| id == unsent));
    // The saved conversation closes first, and another window's answer for
    // it settles the view empty while the unsent one stays open.
    fixture.app.workspace.request_close(fixture.card).unwrap();
    drop(fixture.app.commit_card_removal(fixture.card, None).unwrap());
    assert!(fixture.app.channel_ui.retire_candidates.is_empty());
    let view = &mut fixture.app.workspace_model.views[0];
    view.panes.clear();
    view.retired.push(fixture.card);
    view.revision = 8;
    let received = fixture.listen();

    fixture.app.workspace.request_close(unsent).unwrap();
    drop(fixture.app.commit_card_removal(unsent, None).unwrap());
    assert!(
        fixture
            .app
            .channel_ui
            .retire_candidates
            .contains_key(&fixture.home)
    );
    // What the close's task delivers once the close has landed.
    drop(
        fixture
            .app
            .handle_channel_ui(super::Action::SettleRetirements),
    );

    assert_eq!(
        retirements(&received),
        [ModelEdit::RetireEmptyChannel {
            home: fixture.home,
            expected_view_revision: 8,
        }]
    );
}

/// A window that shows another device keeps that device's channels in its
/// layout, apart from its own. Starting up, neither its registry's
/// reconcile nor its sweep retires them or asks its registry to, and they
/// stay that device's.
#[test]
fn starting_up_leaves_another_devices_channels_alone() {
    use crate::device::{DeviceId, DeviceKey};
    let mut fleet = fixture();
    fleet.title_by_conversation();
    fleet.enter_other_project();
    let device: DeviceId = uuid::Uuid::new_v4().to_string().parse().unwrap();
    let theirs = ChannelId::new();
    let pane = CardId::new();
    let layout = crate::model::DeviceLayout {
        channels: vec![ProjectChannel {
            title_source: crate::model::ChannelTitleSource::Prompt,
            id: theirs,
            project_id: ProjectId::new(),
            title: String::new(),
            ordinal: 1,
            shared: true,
            cards: vec![pane],
            focused: Some(pane),
            checkout: None,
        }],
        cards: Vec::new(),
    };
    Arc::make_mut(&mut fleet.app.durable)
        .device_layouts
        .insert(device, layout.clone());
    let received = fleet.listen();

    // The primary's registry, read again, holds none of that device's
    // channels, and the startup sweep runs.
    let mut read = fleet.app.workspace_model.clone();
    read.sequence += 1;
    drop(
        fleet
            .app
            .apply_workspace_model_update(ModelUpdate::Read(read)),
    );
    fleet.app.allow_empty_channel_sweep();

    let named = format!("{theirs:?}");
    let asked: Vec<_> = std::iter::from_fn(|| received.try_recv().ok())
        .filter(|edit| format!("{edit:?}").contains(&named))
        .collect();
    assert!(asked.is_empty(), "{asked:?}");
    assert_eq!(fleet.app.durable.device_layouts[&device], layout);
    assert!(
        fleet
            .app
            .durable
            .channels
            .iter()
            .all(|row| row.id != theirs)
    );
    assert_eq!(fleet.app.channel_device(theirs), DeviceKey::Device(device));
    assert_eq!(fleet.app.card_device(pane), DeviceKey::Device(device));
    assert!(fleet.app.card_elsewhere(pane));
    assert_eq!(fleet.app.card_device(fleet.card), DeviceKey::Primary);
}

/// The other half, on that device: a window there whose own pane in a
/// channel has closed keeps the channel, starting up, once its registry's
/// view holds a pane another window put there, such as the one the fleet
/// window shows. Without it, the same sweep retires the channel
/// (`the_startup_sweep_retires_empty_channels_off_screen_once`). Publishing that pane
/// to the device's registry is the fleet window's mirror (#5592, step 3).
#[test]
fn a_window_on_the_device_starting_up_keeps_a_channel_the_fleet_window_shows() {
    let mut there = fixture();
    there.title_by_conversation();
    there.enter_other_project();
    there.empty_from_elsewhere();

    // The fleet window's pane arrives in the channel's view.
    let mut shown = there.app.card_state(there.card).unwrap().clone();
    shown.id = CardId::new();
    shown.existence = crate::model::Existence::Open;
    shown.kind = CardKind::Chat(
        crate::chat::fresh_session(
            crate::agent::Provider::Claude,
            TerminalId::new(),
            std::env::temp_dir(),
            &crate::account::Account::system(crate::agent::Provider::Claude),
        )
        .unwrap(),
    );
    let mut published = there.app.workspace_model.clone();
    published
        .views
        .iter_mut()
        .find(|view| view.scope == Scope::Channel(there.channel))
        .unwrap()
        .apply(&Change::Insert {
            pane: Pane::from_card(&shown, None).unwrap(),
            before: None,
        })
        .unwrap();
    published.sequence += 1;
    drop(
        there
            .app
            .apply_workspace_model_update(ModelUpdate::Read(published)),
    );
    // The view brings the pane into this window's channel, as any shared
    // pane, though the window never opened it.
    assert!(
        there
            .app
            .card_state(shown.id)
            .is_some_and(|state| state.existence.is_open())
    );
    assert!(
        !there
            .app
            .card_state(there.card)
            .unwrap()
            .existence
            .is_open()
    );
    let received = there.listen();
    there.app.allow_empty_channel_sweep();
    assert!(retirements(&received).is_empty());
    assert!(there.app.workspace_model.channel(there.channel).is_some());
}

/// Going to a chat in a channel that shows another gives it the keyboard,
/// whichever way it was reached: entering the channel focuses the chat last in
/// front there too, and what is typed next must not go to that one.
#[test]
fn a_chat_opened_in_a_channel_showing_another_takes_the_keyboard() {
    use crate::app::tests::Keyboard;
    type Route = fn(&mut Cagents, SavedConversation, CardId, ChannelId) -> Task<Message>;
    let routes: [(&str, Route); 4] = [
        ("Resume chat", |app, saved, _, _| {
            app.resume_saved_conversation(saved)
        }),
        ("Reopen", |app, _, _, _| {
            app.run_workspace_command(Command::ReopenPane, keyboard::Modifiers::empty())
        }),
        ("its row, a link or a notification", |app, _, beside, _| {
            app.focus_attention_card(beside)
        }),
        ("its channel", |app, _, _, channel| {
            app.select_channel(channel)
        }),
    ];
    for (route, go) in routes {
        let mut fixture = fixture_with(true);
        let saved = fixture.saved();
        let beside = fixture.unsent.unwrap();
        let channel = fixture.channel;
        // The unsent chat beside it keeps the channel, which so isn't retired.
        fixture.app.workspace.request_close(fixture.card).unwrap();
        drop(fixture.app.commit_card_removal(fixture.card, None).unwrap());
        let _other = fixture.enter_other_project();
        drop(fixture.app.workspace.resize_viewport(1600.0));
        let mut window = Keyboard::new(&mut fixture.app);
        let task = go(window.app, saved, beside, channel);
        window.run(task);
        assert_eq!(window.app.durable.active_channel, Some(channel), "{route}");
        let front = window
            .app
            .workspace
            .focused()
            .unwrap_or_else(|| panic!("{route}: no pane is in front"));
        let own = [
            window.app.card_keyboard_focus(front),
            window.app.card_header_widget_id(front),
        ];
        let held = window.focused();
        assert!(
            held.as_ref().is_some_and(|held| own.contains(held)),
            "{route}: {held:?} has the keyboard rather than the pane in front"
        );
    }
}
