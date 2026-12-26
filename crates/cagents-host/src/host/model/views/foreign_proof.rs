//! A chat pane another daemon stamped with its own proof.
//!
//! A second daemon serving the same saved data from another runtime directory
//! (#4118) re-admitted chats the serving daemon still ran and saved their
//! panes under its own host session, dropping their Codex listeners. The
//! panes then named a process that never existed, and a managed agent's pane
//! was fenced because its agent record still named the serving daemon's.

use super::*;
use crate::{
    chat::{NativeContinuity, Session},
    model::{CardKind, HostSessionProof},
};

#[derive(Debug, Default)]
pub(in crate::host) struct ForeignPaneAdoption {
    pub(in crate::host) adopted: Vec<crate::model::TerminalId>,
    pub(in crate::host) failed: Vec<(crate::model::TerminalId, String)>,
}

impl Registry {
    /// Gives each pane showing one of `live`'s chats back to the daemon
    /// serving it, as exactly the session it serves, when
    /// [`restamps_foreign_proof`] holds for them, committing all adopted
    /// panes in one transaction. A failure on one pane rolls back only that
    /// pane and is reported in [`ForeignPaneAdoption::failed`].
    pub(in crate::host) fn adopt_foreign_chat_panes(
        &mut self,
        live: &[Session],
        serving: &HostSessionProof,
    ) -> Result<ForeignPaneAdoption, String> {
        let mut outcome = ForeignPaneAdoption::default();
        if live.is_empty() {
            return Ok(outcome);
        }
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        for session in live {
            tx.execute_batch("SAVEPOINT adopt_foreign_pane")
                .map_err(|error| error.to_string())?;
            match adopt_foreign_chat_pane_in(&tx, session, serving) {
                Ok(true) => {
                    tx.execute_batch("RELEASE adopt_foreign_pane")
                        .map_err(|error| error.to_string())?;
                    outcome.adopted.push(session.id);
                }
                Ok(false) => {
                    tx.execute_batch("ROLLBACK TO adopt_foreign_pane; RELEASE adopt_foreign_pane")
                        .map_err(|error| error.to_string())?;
                }
                Err(error) => {
                    tx.execute_batch("ROLLBACK TO adopt_foreign_pane; RELEASE adopt_foreign_pane")
                        .map_err(|rollback_error| rollback_error.to_string())?;
                    outcome.failed.push((session.id, error));
                }
            }
        }
        if !outcome.adopted.is_empty() {
            tx.commit().map_err(|error| error.to_string())?;
        }
        Ok(outcome)
    }

    /// Gives the pane showing `live`'s chat back to the daemon serving it,
    /// as exactly the session it serves, when [`restamps_foreign_proof`]
    /// holds for them. `live` is a chat this daemon serves now, as its actor
    /// holds it. Returns whether the pane changed.
    #[cfg(test)]
    pub(in crate::host) fn adopt_foreign_chat_pane(
        &mut self,
        live: &Session,
        serving: &HostSessionProof,
    ) -> Result<bool, String> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let adopted = adopt_foreign_chat_pane_in(&tx, live, serving)?;
        if adopted {
            tx.commit().map_err(|error| error.to_string())?;
        }
        Ok(adopted)
    }
}

fn adopt_foreign_chat_pane_in(
    tx: &Connection,
    live: &Session,
    serving: &HostSessionProof,
) -> Result<bool, String> {
    let Some(id) = store::chat_pane(tx, live.id)? else {
        return Ok(false);
    };
    let Some(saved) = store::saved_pane(tx, id)? else {
        return Ok(false);
    };
    let CardKind::Chat(current) = &saved.kind else {
        return Ok(false);
    };
    if !restamps_foreign_proof(current, live, serving) {
        return Ok(false);
    }
    let Some(scope) = owner(tx, id)? else {
        return Ok(false);
    };
    let mut view = read(tx, &scope)?;
    let before = view.clone();
    if view.retired.contains(&id) || view.panes.iter().filter(|pane| pane.id == id).count() != 1 {
        return Ok(false);
    }
    let pane = view.panes.iter_mut().find(|pane| pane.id == id).unwrap();
    let CardKind::Chat(current) = &pane.kind else {
        return Ok(false);
    };
    if !restamps_foreign_proof(current, live, serving) {
        return Ok(false);
    }
    // An open agent on this chat that names another process keeps its
    // pane as the agent knows it, rather than fenced from it.
    let actor = crate::agent_execution::HostedSession::Chat(live.clone());
    if super::super::execution::agent_for_session_in(tx, live.id)?
        .and_then(|agent| agent.session)
        .is_some_and(|session| !session.same_process(&actor))
    {
        return Ok(false);
    }
    let adopted = crate::workspace_model::views::Pane {
        kind: CardKind::Chat(live.clone()),
        ..pane.clone()
    };
    if store::resource_holder(tx, &adopted)?.is_some() {
        return Ok(false);
    }
    *pane = adopted;
    view.revision = store::next_revision(tx)?;
    terminal_retention::sync_view_pins(tx, &view.panes)?;
    store::store(tx, &view)?;
    bindings::sync(tx, &before, &view)?;
    tx.execute(
        "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
        [],
    )
    .map_err(|error| error.to_string())?;
    Ok(true)
}

/// `pane`, new to the store, showing the conversation its agent last went on
/// in, and the session it named, when the pane names a session of an earlier
/// daemon that the agent has moved on from. A window can still hold that
/// session: an agent that was cut off is reopened without one. Only the one
/// open agent of that lineage counts, in exactly the session its record holds.
/// That can be an earlier daemon's too: the agent went on under it and has had
/// nothing to do since the `serving` one replaced it.
pub(super) fn reopened_agent_pane(
    db: &Connection,
    pane: &crate::workspace_model::views::Pane,
    serving: Option<&HostSessionProof>,
) -> Result<
    Option<(
        crate::workspace_model::views::Pane,
        crate::model::TerminalId,
    )>,
    String,
> {
    use crate::agent_execution::HostedSession;
    let CardKind::Chat(named) = &pane.kind else {
        return Ok(None);
    };
    let (Some(serving), Some(proof)) = (serving, named.proof.as_ref()) else {
        return Ok(None);
    };
    if proof == serving || !proof.is_complete() {
        return Ok(None);
    }
    let Some(agent) = super::super::lineage::open_agent_in(db, named.id)? else {
        return Ok(None);
    };
    let Some(HostedSession::Chat(current)) = agent.session else {
        return Ok(None);
    };
    if !shows_resumed(named, &current)
        || (current.id != named.id
            && !Registry::predecessors_in(db, current.id)?.contains(&named.id))
    {
        return Ok(None);
    }
    let previous = named.id;
    Ok(Some((
        crate::workspace_model::views::Pane {
            kind: CardKind::Chat(current),
            ..pane.clone()
        },
        previous,
    )))
}

/// Whether `pane`, new to the store, shows a chat under the proof of a daemon
/// other than the `serving` one, and not as an open agent's record holds it.
/// The agent's own process may be shown before it is reopened, which then
/// moves the pane along.
pub(super) fn unvouched_chat(
    db: &Connection,
    pane: &crate::workspace_model::views::Pane,
    serving: &HostSessionProof,
) -> Result<bool, String> {
    let CardKind::Chat(chat) = &pane.kind else {
        return Ok(false);
    };
    Ok(chat.proof.as_ref().is_some_and(|proof| proof != serving)
        && !pane_agent(db, pane)?.is_some_and(|agent| current_agent_process(&agent, pane)))
}

/// Whether `pane` shows the chat `live` is, under the proof of a daemon that
/// served this boot's data beside the `serving` one and no longer does, so
/// that it can show `live` itself. Every field that names the conversation
/// and how it runs must already be `live`'s; only the proof, a dropped Codex
/// listener, and continuity the actor knows better may differ. The listener
/// comes from `live`, which holds its own allocation, never from the pane.
pub(super) fn restamps_foreign_proof(
    pane: &Session,
    live: &Session,
    serving: &HostSessionProof,
) -> bool {
    let (Some(foreign), Some(issued)) = (pane.proof.as_ref(), live.proof.as_ref()) else {
        return false;
    };
    let conversation = |session: &Session| {
        session
            .launch
            .session_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
    };
    issued == serving
        && serving.is_complete()
        && live.has_valid_native_continuity()
        && foreign.is_complete()
        && foreign.boot_id == serving.boot_id
        && foreign.host_session_id != serving.host_session_id
        && pane.id == live.id
        && pane.launch.provider == live.launch.provider
        && pane.launch.recipe == live.launch.recipe
        && conversation(pane).is_some()
        && conversation(pane) == conversation(live)
        && (pane.native_continuity == live.native_continuity
            || pane.native_continuity == NativeContinuity::ReconnectOnly)
        && (pane.launch.provider != crate::agent::Provider::Codex || live.owns_codex_listener())
        && (pane.owned_codex_listener.is_none()
            || pane.owned_codex_listener == live.owned_codex_listener)
        && match (&pane.terminal, &live.terminal) {
            (None, None) => true,
            (Some(shown), Some(served))
                if shown.owned_codex_listener.is_none()
                    || shown.owned_codex_listener == served.owned_codex_listener =>
            {
                let mut shown = shown.clone();
                shown.continuity = served.continuity.clone();
                shown.owned_codex_listener = served.owned_codex_listener.clone();
                shown.id == pane.id && &shown == served
            }
            _ => false,
        }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent_execution::HostedSession,
        chat::{Launch, OwnedCodexListener},
        model::{BootId, CardId, HostIncarnation, HostSessionId, LaunchRecipe, TerminalId},
        workspace_model::views::{Pane, Scope},
    };

    fn proof(host_session: &str, boot: &str) -> HostSessionProof {
        HostSessionProof {
            host_session_id: HostSessionId::new(host_session),
            boot_id: BootId::new(boot),
            host_incarnation: HostIncarnation::new(format!("{host_session}-incarnation")),
        }
    }

    /// A Codex chat as the serving daemon's actor holds it, with the listener
    /// it allocated, and the pane a second daemon saved for it: stamped with
    /// that daemon's proof in the same boot, and without the listener.
    fn chat() -> (Session, Session) {
        let id = TerminalId::new();
        let socket =
            std::path::PathBuf::from(format!("/run/user/1000/cagents-codex-{id}/control.sock"));
        let live = Session {
            id,
            launch: Launch {
                provider: crate::agent::Provider::Codex,
                recipe: LaunchRecipe {
                    program: "/usr/bin/codex".into(),
                    arguments: vec!["--remote".into(), format!("unix://{}", socket.display())],
                    working_directory: "/repo".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: Some("thread".into()),
                draft_model: None,
            },
            proof: Some(proof("serving", "boot")),
            terminal: None,
            owned_codex_listener: Some(OwnedCodexListener {
                socket,
                allocator: proof("earlier", "boot"),
            }),
            native_continuity: Default::default(),
        };
        assert!(live.owns_codex_listener());
        let stamped = Session {
            proof: Some(proof("second", "boot")),
            owned_codex_listener: None,
            ..live.clone()
        };
        (live, stamped)
    }

    fn registry_with(session: &Session) -> (Registry, tempfile::TempDir, ChannelId, CardId) {
        let directory = tempfile::tempdir().unwrap();
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: "/repo".into(),
                name: "repo".into(),
                kind: Default::default(),
            })
            .unwrap();
        let channel = ChannelId::new();
        registry
            .apply(&ModelEdit::CreateChannel {
                id: channel,
                repository: "/repo".into(),
                title: "view".into(),
                title_source: Default::default(),
                checkout: None,
            })
            .unwrap();
        let pane = CardId::new();
        registry
            .apply(&ModelEdit::SeedView {
                scope: Scope::Channel(channel),
                panes: vec![Pane {
                    id: pane,
                    title: "chat".into(),
                    user_title: None,
                    agent_title: None,
                    pending_terminal_start: false,
                    width_fraction: 0.5,
                    scope: Some("/repo".into()),
                    kind: CardKind::Chat(session.clone()),
                }],
                closed: vec![],
            })
            .unwrap();
        (registry, directory, channel, pane)
    }

    fn shown(registry: &Registry, channel: ChannelId, pane: CardId) -> Pane {
        registry
            .model()
            .unwrap()
            .views
            .into_iter()
            .find(|view| view.scope == Scope::Channel(channel))
            .unwrap()
            .panes
            .into_iter()
            .find(|candidate| candidate.id == pane)
            .unwrap()
    }

    #[test]
    fn a_pane_another_daemon_stamped_shows_the_chat_this_daemon_serves_again() {
        let (live, stamped) = chat();
        let serving = live.proof.clone().unwrap();
        let (mut registry, _directory, channel, pane) = registry_with(&stamped);
        let agent = HostedSession::Chat(live.clone());
        // Fenced: the agent's chat is not the process the pane names.
        assert!(!agent.same_process(&HostedSession::Chat(stamped.clone())));

        assert!(registry.adopt_foreign_chat_pane(&live, &serving).unwrap());

        let adopted = shown(&registry, channel, pane);
        assert_eq!(adopted.kind, CardKind::Chat(live.clone()));
        let CardKind::Chat(adopted) = adopted.kind else {
            unreachable!()
        };
        assert!(agent.same_process(&HostedSession::Chat(adopted.clone())));
        assert_eq!(
            adopted.owned_codex_listener, live.owned_codex_listener,
            "the listener comes back from the actor's own allocation"
        );
        assert!(
            !registry.adopt_foreign_chat_pane(&live, &serving).unwrap(),
            "a pane already showing the chat is left alone"
        );
    }

    fn open_agent(registry: &Registry, channel: ChannelId, session: &Session) {
        let mut agent = crate::agent_execution::Agent::fixture_placed_in(channel);
        agent.session = Some(HostedSession::Chat(session.clone()));
        registry
            .db
            .execute(
                "INSERT INTO agents(id, origin, record, session_id, closed) \
                 VALUES (?1, '\"User\"', ?2, ?3, 0)",
                rusqlite::params![
                    agent.id.to_string(),
                    serde_json::to_string(&agent).unwrap(),
                    session.id.to_string()
                ],
            )
            .unwrap();
    }

    #[test]
    fn a_pane_whose_agent_names_another_process_stays_as_the_agent_knows_it() {
        let (live, stamped) = chat();
        let serving = live.proof.clone().unwrap();
        let (mut registry, _directory, channel, pane) = registry_with(&stamped);
        open_agent(&registry, channel, &stamped);

        assert!(!registry.adopt_foreign_chat_pane(&live, &serving).unwrap());
        assert_eq!(
            shown(&registry, channel, pane).kind,
            CardKind::Chat(stamped)
        );
    }

    /// As in #4118: restore has rebound the agent to the chat this daemon
    /// serves, and only its pane still names the other daemon.
    #[test]
    fn a_pane_whose_agent_names_the_served_chat_is_restamped() {
        let (live, stamped) = chat();
        let serving = live.proof.clone().unwrap();
        let (mut registry, _directory, channel, pane) = registry_with(&stamped);
        open_agent(&registry, channel, &live);

        assert!(registry.adopt_foreign_chat_pane(&live, &serving).unwrap());
        assert_eq!(shown(&registry, channel, pane).kind, CardKind::Chat(live));
    }

    #[test]
    fn a_pane_naming_another_conversation_stays_fenced() {
        let (live, mut stamped) = chat();
        stamped.launch.session_id = Some("another thread".into());
        let serving = live.proof.clone().unwrap();
        let (mut registry, _directory, channel, pane) = registry_with(&stamped);

        assert!(!registry.adopt_foreign_chat_pane(&live, &serving).unwrap());
        assert_eq!(
            shown(&registry, channel, pane).kind,
            CardKind::Chat(stamped)
        );
    }

    #[test]
    fn only_a_pane_with_nothing_but_its_proof_wrong_is_restamped() {
        let (live, stamped) = chat();
        let serving = live.proof.clone().unwrap();
        assert!(restamps_foreign_proof(&stamped, &live, &serving));
        let differing: Vec<(&str, Box<dyn Fn(&mut Session, &mut Session)>)> = vec![
            (
                "an earlier boot",
                Box::new(|pane, _| pane.proof = Some(proof("second", "earlier boot"))),
            ),
            (
                "the serving proof",
                Box::new(|pane, live| pane.proof = live.proof.clone()),
            ),
            (
                "an incomplete proof",
                Box::new(|pane, _| pane.proof = Some(proof("", "boot"))),
            ),
            ("no proof", Box::new(|pane, _| pane.proof = None)),
            (
                "another chat",
                Box::new(|pane, _| pane.id = TerminalId::new()),
            ),
            (
                "another provider",
                Box::new(|pane, _| pane.launch.provider = crate::agent::Provider::Claude),
            ),
            (
                "another recipe",
                Box::new(|pane, _| pane.launch.recipe.working_directory = "/elsewhere".into()),
            ),
            (
                "no conversation",
                Box::new(|pane, live| {
                    pane.launch.session_id = None;
                    live.launch.session_id = None;
                }),
            ),
            (
                "another listener",
                Box::new(|pane, _| {
                    pane.owned_codex_listener = Some(OwnedCodexListener {
                        socket: "/elsewhere/control.sock".into(),
                        allocator: proof("second", "boot"),
                    })
                }),
            ),
            (
                "an actor without its listener",
                Box::new(|_, live| live.owned_codex_listener = None),
            ),
            (
                "an actor another daemon serves",
                Box::new(|_, live| live.proof = Some(proof("second", "boot"))),
            ),
        ];
        for (case, change) in differing {
            let (mut live, mut stamped) = chat();
            change(&mut stamped, &mut live);
            assert!(!restamps_foreign_proof(&stamped, &live, &serving), "{case}");
        }
    }

    fn chat_pane(id: CardId, session: &Session) -> Pane {
        Pane {
            id,
            title: "chat".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            scope: Some("/repo".into()),
            kind: CardKind::Chat(session.clone()),
        }
    }

    fn sequence_and_clock(registry: &Registry) -> (i64, i64) {
        let sequence: i64 = registry
            .db
            .query_row("SELECT sequence FROM metadata WHERE key = 0", [], |row| {
                row.get(0)
            })
            .unwrap();
        let clock: i64 = registry
            .db
            .query_row(
                "SELECT last FROM view_revision_clock WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        (sequence, clock)
    }

    fn multi_view_registry(
        channel_a_panes: Vec<Pane>,
        channel_b_panes: Vec<Pane>,
    ) -> (Registry, tempfile::TempDir, ChannelId, ChannelId) {
        let directory = tempfile::tempdir().unwrap();
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: "/repo".into(),
                name: "repo".into(),
                kind: Default::default(),
            })
            .unwrap();
        let channel_a = ChannelId::new();
        let channel_b = ChannelId::new();
        for (id, title, panes) in [
            (channel_a, "view-a", channel_a_panes),
            (channel_b, "view-b", channel_b_panes),
        ] {
            registry
                .apply(&ModelEdit::CreateChannel {
                    id,
                    repository: "/repo".into(),
                    title: title.into(),
                    title_source: Default::default(),
                    checkout: None,
                })
                .unwrap();
            if !panes.is_empty() {
                registry
                    .apply(&ModelEdit::SeedView {
                        scope: Scope::Channel(id),
                        panes,
                        closed: vec![],
                    })
                    .unwrap();
            }
        }
        (registry, directory, channel_a, channel_b)
    }

    #[test]
    fn batch_adoption_restamps_panes_across_same_and_different_views_in_one_tx() {
        let (live1, stamped1) = chat();
        let (live2, stamped2) = chat();
        let (live3, stamped3) = chat();
        let serving = live1.proof.clone().unwrap();
        let (pane1, pane2, pane3) = (CardId::new(), CardId::new(), CardId::new());
        let (mut registry, _directory, channel_a, channel_b) = multi_view_registry(
            vec![chat_pane(pane1, &stamped1), chat_pane(pane2, &stamped2)],
            vec![chat_pane(pane3, &stamped3)],
        );
        let (seq_before, clock_before) = sequence_and_clock(&registry);

        let outcome = registry
            .adopt_foreign_chat_panes(&[live1.clone(), live2.clone(), live3.clone()], &serving)
            .unwrap();
        assert_eq!(outcome.adopted, vec![live1.id, live2.id, live3.id]);
        assert!(outcome.failed.is_empty());
        assert_eq!(
            shown(&registry, channel_a, pane1).kind,
            CardKind::Chat(live1)
        );
        assert_eq!(
            shown(&registry, channel_a, pane2).kind,
            CardKind::Chat(live2)
        );
        assert_eq!(
            shown(&registry, channel_b, pane3).kind,
            CardKind::Chat(live3)
        );
        assert_eq!(
            sequence_and_clock(&registry),
            (seq_before + 3, clock_before + 3)
        );
    }

    #[test]
    fn batch_adoption_rolls_back_only_failing_pane_when_middle_pane_fails() {
        let (live1, stamped1) = chat();
        let (live2, stamped2) = chat();
        let (live3, stamped3) = chat();
        let serving = live1.proof.clone().unwrap();
        let (pane1, pane2, pane3) = (CardId::new(), CardId::new(), CardId::new());
        let (mut registry, _directory, channel_a, channel_b) = multi_view_registry(
            vec![chat_pane(pane1, &stamped1), chat_pane(pane2, &stamped2)],
            vec![chat_pane(pane3, &stamped3)],
        );
        registry
            .db
            .execute_batch(&format!(
                "CREATE TRIGGER fail_second_pane BEFORE UPDATE ON panes
                 WHEN NEW.id = '{pane2}'
                 BEGIN
                     SELECT RAISE(ABORT, 'injected foreign pane failure');
                 END;"
            ))
            .unwrap();
        let (seq_before, clock_before) = sequence_and_clock(&registry);

        let outcome = registry
            .adopt_foreign_chat_panes(&[live1.clone(), live2.clone(), live3.clone()], &serving)
            .unwrap();
        assert_eq!(outcome.adopted, vec![live1.id, live3.id]);
        assert_eq!(outcome.failed.len(), 1);
        assert_eq!(outcome.failed[0].0, live2.id);
        assert!(
            outcome.failed[0]
                .1
                .contains("injected foreign pane failure"),
            "{:?}",
            outcome.failed
        );
        assert_eq!(
            shown(&registry, channel_a, pane1).kind,
            CardKind::Chat(live1)
        );
        assert_eq!(
            shown(&registry, channel_a, pane2).kind,
            CardKind::Chat(stamped2)
        );
        assert_eq!(
            shown(&registry, channel_b, pane3).kind,
            CardKind::Chat(live3)
        );
        assert_eq!(
            sequence_and_clock(&registry),
            (seq_before + 2, clock_before + 2)
        );
    }

    #[test]
    fn clean_batch_leaves_sequence_and_view_revision_clock_untouched() {
        let (live1, _stamped1) = chat();
        let (live2, _stamped2) = chat();
        let serving = live1.proof.clone().unwrap();
        let (pane1, pane2) = (CardId::new(), CardId::new());
        let (mut registry, _directory, _channel_a, _channel_b) = multi_view_registry(
            vec![chat_pane(pane1, &live1), chat_pane(pane2, &live2)],
            vec![],
        );
        let before = sequence_and_clock(&registry);

        let outcome = registry
            .adopt_foreign_chat_panes(&[live1, live2], &serving)
            .unwrap();
        assert!(outcome.adopted.is_empty());
        assert!(outcome.failed.is_empty());
        assert_eq!(sequence_and_clock(&registry), before);
    }
}
