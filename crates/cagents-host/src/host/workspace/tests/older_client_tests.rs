//! What a window or computer from before OpenCode and Mistral Vibe can do to,
//! and learns of, a workspace that holds their chats.

use super::*;
use crate::{
    agent::Provider,
    host::{client::older_clients::older_client, delivery::Outbound},
    terminal_ipc::{MISTRAL_VIBE, OPENCODE},
    workspace_model::views::Change,
};

/// The fixture's first client, which is of this version.
const CURRENT: ClientId = 1;
/// The fixture's second, which here predates both providers.
const OLDER: ClientId = 2;

/// A workspace open in a window of this version and in one from before the
/// providers the daemon knows.
fn shared() -> (tempfile::TempDir, SharedHost, Arc<DeliveryQueue>) {
    let (directory, host, delivery) = fixture();
    delivery.speak_older(older_client(OPENCODE.min(MISTRAL_VIBE) - 1).unwrap());
    edit(&host, CURRENT, open_project(directory.path())).unwrap();
    (directory, host, delivery)
}

fn chat(provider: Provider) -> Pane {
    Pane {
        id: CardId::new(),
        title: format!("Ask {}", provider.label()),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.5,
        scope: None,
        kind: CardKind::Chat(crate::chat::Session {
            id: TerminalId::new(),
            launch: crate::chat::Launch {
                provider,
                recipe: LaunchRecipe {
                    program: provider.executable().into(),
                    arguments: Vec::new(),
                    working_directory: "/repo".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: None,
                draft_model: None,
            },
            proof: None,
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        }),
    }
}

/// A channel holding a chat with each of `providers`.
fn channel(host: &SharedHost, root: &std::path::Path, providers: &[Provider]) -> ChannelId {
    let id = ChannelId::new();
    edit(
        host,
        CURRENT,
        ModelEdit::CreateChannel {
            id,
            repository: root.to_owned(),
            title: "Shared".into(),
            title_source: Default::default(),
            checkout: None,
        },
    )
    .unwrap();
    edit(
        host,
        CURRENT,
        ModelEdit::SeedView {
            scope: Scope::Channel(id),
            panes: providers.iter().copied().map(chat).collect(),
            closed: Vec::new(),
        },
    )
    .unwrap();
    id
}

/// An older window asked whether to delete only the chats it could show, or
/// saw an empty channel and didn't ask.
#[test]
fn an_older_client_cannot_delete_a_chat_it_was_never_shown() {
    let (directory, host, _) = shared();
    let root = directory.path().canonicalize().unwrap();
    let refused = |client, asked: ModelEdit| {
        let before = snapshot(&host, None).unwrap();
        let refusal = edit(&host, client, asked).unwrap_err();
        assert_eq!(snapshot(&host, None).unwrap(), before);
        assert!(!refusal.retryable);
        refusal.message
    };

    for providers in [&[Provider::Vibe][..], &[Provider::Claude, Provider::Vibe]] {
        let id = channel(&host, &root, providers);
        let delete = ModelEdit::DeleteChannel { id };
        assert_eq!(
            refused(OLDER, delete.clone()),
            "This channel holds \"Ask Mistral Vibe\", a chat that only a newer cagents can \
             show. Update cagents here, or close the channel from a newer one."
        );
        edit(&host, CURRENT, delete).unwrap();
    }

    let familiar = channel(&host, &root, &[Provider::Claude]);
    edit(&host, OLDER, ModelEdit::DeleteChannel { id: familiar }).unwrap();

    let channels = [channel(&host, &root, &[Provider::OpenCode])];
    let close = ModelEdit::CloseProject {
        repository: root.clone(),
    };
    let confirmed = ModelEdit::CloseConfirmedProject {
        repository: root.clone(),
        channels: channels.into(),
    };
    for asked in [close.clone(), confirmed.clone()] {
        assert!(refused(OLDER, asked).starts_with("This project holds \"Ask OpenCode\""));
    }
    edit(&host, CURRENT, confirmed).unwrap();

    let reopen = ModelEdit::ReopenProject {
        repository: root.clone(),
        name: "Fixture".into(),
        kind: Default::default(),
    };
    edit(&host, CURRENT, reopen).unwrap();
    channel(&host, &root, &[Provider::Claude]);
    edit(&host, OLDER, close).unwrap();
    assert!(snapshot(&host, None).unwrap().projects.is_empty());
}

/// The edit that adds such a chat still reaches an older window, as one made
/// to the agents: it reads the view again, and keeps what else the edit did.
#[test]
fn an_older_client_learns_what_an_edit_it_cannot_read_changed() {
    let (directory, host, older) = shared();
    let root = directory.path().canonicalize().unwrap();
    let id = channel(&host, &root, &[Provider::Claude]);
    let scope = Scope::Channel(id);
    let revision = |host: &SharedHost| {
        let views = snapshot(host, None).unwrap().views;
        let view = views.iter().find(|view| view.scope == scope).unwrap();
        view.revision
    };
    let proof = host.lock().unwrap().proof_handle();

    for (provider, known) in [(Provider::Claude, true), (Provider::Vibe, false)] {
        let insert = ModelEdit::ChangeView {
            scope: scope.clone(),
            expected_revision: revision(&host),
            operation: uuid::Uuid::new_v4(),
            change: Change::Insert {
                pane: chat(provider),
                before: None,
            },
        };
        let receipt = edit_delta(&host, CURRENT, insert.clone()).unwrap();
        older
            .push(Outbound::broadcast(
                &proof,
                ServerMessage::WorkspaceModelEdited {
                    sequence: receipt.sequence,
                    edit: insert.clone(),
                    effects: receipt.effects.clone(),
                },
            ))
            .unwrap();
        let ServerMessage::WorkspaceModelEdited {
            sequence,
            edit,
            effects,
        } = older.pop().unwrap().into_message()
        else {
            panic!("expected the edit");
        };
        assert_eq!(sequence, receipt.sequence);
        assert_eq!(effects, receipt.effects);
        assert!(effects.views.iter().any(|view| view.scope == scope));
        let sent = if known {
            insert
        } else {
            ModelEdit::AgentsChanged
        };
        assert_eq!(edit, sent);
    }
}
