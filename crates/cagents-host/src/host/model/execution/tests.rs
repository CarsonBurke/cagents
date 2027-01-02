use super::super::MessageHandoff;
use super::admission::MAX_QUEUED;
use super::*;
use crate::{
    account::Account,
    agent::Provider,
    agent_execution::{
        AcceptanceError, Destination, Spec, Surface, Target,
        concurrency::{self, Holder, LimitReached},
    },
    model::ProjectKind,
    workspace_model::ModelEdit,
};

#[test]
fn archived_rows_do_not_consume_the_agent_inventory_limit() {
    let (mut registry, _, request) = fixture();
    let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let session = source();
    let standalone = registry
        .bind_agent(accepted.agent.id, None, session)
        .unwrap();
    let origin = encode(&Origin::Automation {
        id: uuid::Uuid::new_v4(),
    })
    .unwrap();
    // Each archived row retains a distinct session ID.
    let inserted = registry
        .db
        .execute(
            "WITH RECURSIVE numbers(n) AS (
                 VALUES(1) UNION ALL SELECT n + 1 FROM numbers WHERE n < 1024
             ), archived(id, session) AS (
                 SELECT printf('00000000-0000-4000-8000-%012x', n),
                        printf('10000000-0000-4000-8000-%012x', n) FROM numbers
             )
             INSERT INTO agents(id,origin,record,session_id,closed,workspace_visible)
             SELECT archived.id, ?2, json_set(agents.record,
                    '$.id', archived.id, '$.origin', json(?2),
                    '$.session.Chat.id', archived.session, '$.process_end', archived.session),
                    archived.session, 0, 0
             FROM agents CROSS JOIN archived WHERE agents.id=?1",
            params![standalone.id.to_string(), origin],
        )
        .unwrap();
    assert_eq!(inserted, 1024);
    let live = std::slice::from_ref(&standalone);
    assert_eq!(registry.agents(None).unwrap().as_slice(), live);
    assert_eq!(registry.workspace_agents().unwrap().as_slice(), live);
    assert_eq!(registry.agent_labels().unwrap()[0].0, standalone.id);
    let archived: AgentId = "00000000-0000-4000-8000-000000000001".parse().unwrap();
    let history = registry.agent(archived).unwrap();
    assert_eq!(history.id, archived);
    assert!(
        registry
            .agent_for_session(history.session.unwrap().id())
            .unwrap()
            .is_none()
    );
}

/// #9142: each failed start of a saved conversation used to leave a channel
/// with nothing in it.
#[test]
fn a_saved_conversation_tried_again_after_it_failed_to_start_goes_in_the_same_channel() {
    let (mut registry, _directory, request) = fixture();
    let saved = |conversation: &str, key: &str| {
        let Destination::New(spec) = &request.destination else {
            unreachable!()
        };
        Submit {
            destination: Destination::Saved(
                Spec {
                    account: Some(Account::system(spec.provider).id()),
                    ..spec.clone()
                },
                crate::agent_execution::Saved {
                    conversation: conversation.into(),
                    transcript: "/fixture/conversation.jsonl".into(),
                    title: Some("Fix invoice rounding".into()),
                },
            ),
            idempotency_key: key.into(),
            ..request.clone()
        }
    };
    let fail = |registry: &mut Registry, accepted: &Accepted| {
        registry
            .report_agent_run(
                accepted.run.id,
                accepted.run.revision,
                Update::Finished {
                    state: State::Failed,
                    result: Default::default(),
                },
                2,
            )
            .unwrap();
    };
    let first = registry
        .submit_agent(&Origin::User, &saved("a", "first"), 1)
        .unwrap();
    // While it may still start, the conversation is its own.
    registry
        .submit_agent(&Origin::User, &saved("a", "too soon"), 1)
        .unwrap_err();
    fail(&mut registry, &first);
    let again = registry
        .submit_agent(&Origin::User, &saved("a", "again"), 3)
        .unwrap();
    assert_ne!(again.agent.id, first.agent.id);
    assert_eq!(again.agent.channel(), first.agent.channel());
    // Another conversation's start is no part of it.
    let other = registry
        .submit_agent(&Origin::User, &saved("b", "other"), 3)
        .unwrap();
    assert_ne!(other.agent.channel(), first.agent.channel());
    assert_eq!(registry.model().unwrap().channels.len(), 2);

    // Nor is a channel the person removed brought back.
    fail(&mut registry, &again);
    let removed = first.agent.channel().unwrap();
    registry
        .apply(&ModelEdit::DeleteChannel { id: removed })
        .unwrap();
    let last = registry
        .submit_agent(&Origin::User, &saved("a", "last"), 4)
        .unwrap();
    assert_ne!(last.agent.channel(), Some(removed));
}

#[test]
fn a_hosting_agent_without_a_run_has_no_latest_run_state() {
    let (mut registry, _, request) = fixture();
    let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let hosting = registry
        .bind_agent(accepted.agent.id, None, source())
        .unwrap();
    assert_eq!(
        registry.latest_agent_run_state(hosting.id).unwrap(),
        Some((accepted.run.id, accepted.run.state))
    );
    // A live agent hosting another session, with no run of its own.
    let (agent, session) = (
        "00000000-0000-4000-8000-000000000001",
        "10000000-0000-4000-8000-000000000001",
    );
    registry
        .db
        .execute(
            "INSERT INTO agents(id,origin,record,session_id,closed,workspace_visible)
                 SELECT ?2, origin, json_set(record, '$.id', ?2, '$.session.Chat.id', ?3),
                        ?3, 0, 1
                 FROM agents WHERE id=?1",
            params![hosting.id.to_string(), agent, session],
        )
        .unwrap();
    let session: crate::model::TerminalId = session.parse().unwrap();
    let [runless] = registry
        .agents_hosting([session, hosting.session.as_ref().unwrap().id()])
        .unwrap()
        .into_iter()
        .filter(|found| found.id != hosting.id)
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    assert_eq!(runless.id, agent.parse().unwrap());
    assert_eq!(registry.latest_agent_run_state(runless.id).unwrap(), None);
}

#[test]
fn execution_delta_carries_acceptance_and_run_transition_without_model_read() {
    let (mut registry, _, request) = fixture();
    registry.discard_execution_delta().unwrap();
    let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let (sequence, effects) = registry.execution_delta().unwrap();
    assert_eq!(sequence, registry.execution_sequence().unwrap());
    assert_eq!(effects.agents, vec![accepted.agent.clone()]);
    assert_eq!(effects.channels.len(), 1);
    assert_eq!(effects.channels[0].id, accepted.agent.channel().unwrap());
    assert!(effects.views.is_empty());
    assert!(registry.execution_delta().unwrap().1.is_empty());

    registry
        .update_agent_run(
            accepted.run.id,
            accepted.run.revision,
            Update::Started {
                provider_key: "delta-fixture".into(),
            },
            2,
        )
        .unwrap();
    let (next, effects) = registry.execution_delta().unwrap();
    assert!(next > sequence);
    assert_eq!(effects.agents, vec![accepted.agent]);
    assert!(effects.views.is_empty());
    assert!(effects.channels.is_empty());
    assert!(registry.execution_delta().unwrap().1.is_empty());
}

fn delta_pane_fixture() -> (
    Registry,
    tempfile::TempDir,
    Accepted,
    HostedSession,
    crate::workspace_model::views::Scope,
) {
    pane_fixture(source())
}

/// An agent bound to `source`, with a pane that shows it.
fn pane_fixture(
    source: HostedSession,
) -> (
    Registry,
    tempfile::TempDir,
    Accepted,
    HostedSession,
    crate::workspace_model::views::Scope,
) {
    let (mut registry, directory, request) = fixture();
    let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let scope = seed_agent_pane(&mut registry, &accepted, &source);
    registry.discard_execution_delta().unwrap();
    (registry, directory, accepted, source, scope)
}

/// Binds the agent of `accepted` to `source`, and shows that in its pane.
fn seed_agent_pane(
    registry: &mut Registry,
    accepted: &Accepted,
    source: &HostedSession,
) -> crate::workspace_model::views::Scope {
    use crate::{
        model::{CardId, CardKind},
        workspace_model::views::{Pane, Scope},
    };
    registry
        .bind_agent(accepted.agent.id, None, source.clone())
        .unwrap();
    let scope = Scope::Channel(accepted.agent.channel().unwrap());
    let kind = match source {
        HostedSession::Chat(chat) => CardKind::Chat(chat.clone()),
        HostedSession::Terminal(terminal) => CardKind::Terminal(terminal.clone()),
    };
    registry
        .apply(&ModelEdit::SeedView {
            scope: scope.clone(),
            panes: vec![Pane {
                id: CardId::from_uuid(accepted.agent.id.as_uuid()),
                title: "Delta fixture".into(),
                user_title: None,
                agent_title: None,
                width_fraction: 0.5,
                pending_terminal_start: false,
                kind,
                scope: None,
            }],
            closed: vec![],
        })
        .unwrap();
    scope
}

#[test]
fn execution_delta_inventory_is_connection_local_and_reads_current_snapshot() {
    let (mut registry, directory, request) = fixture();
    let mut execution = registry.execution_connection().unwrap();
    let accepted = execution.submit_agent(&Origin::User, &request, 1).unwrap();
    let public_channel = ChannelId::new();
    registry
        .apply(&ModelEdit::CreateChannel {
            id: public_channel,
            repository: directory.path().into(),
            title: "Other connection".into(),
            title_source: Default::default(),
            checkout: None,
        })
        .unwrap();
    let (sequence, effects) = execution.execution_delta().unwrap();
    assert_eq!(sequence, registry.execution_sequence().unwrap());
    assert_eq!(effects.channels.len(), 1);
    assert_eq!(effects.channels[0].id, accepted.agent.channel().unwrap());
    assert_eq!(effects.agents, vec![accepted.agent]);
    assert!(registry.execution_delta().unwrap().1.is_empty());
}

#[test]
fn execution_delta_scope_delete_and_recreate_keeps_logical_revision_basis() {
    let (mut registry, _, accepted, _, scope) = delta_pane_fixture();
    let before = registry.view_revision(&scope).unwrap();
    let channel = accepted.agent.channel().unwrap();
    let tx = registry.db.transaction().unwrap();
    tx.execute(
        "DELETE FROM view_scopes WHERE channel=?1",
        [channel.to_string()],
    )
    .unwrap();
    tx.execute(
        "INSERT INTO view_scopes(channel,revision) VALUES(?1,?2)",
        params![channel.to_string(), before + 1],
    )
    .unwrap();
    tx.execute("UPDATE metadata SET sequence=sequence+1 WHERE key=0", [])
        .unwrap();
    tx.commit().unwrap();
    let (_, effects) = registry.execution_delta().unwrap();
    assert_eq!(
        effects.views,
        vec![crate::workspace_model::delta::ViewRevision {
            scope,
            before: Some(before),
            after: Some(before + 1),
        }]
    );
    assert_eq!(
        effects.closed,
        vec![crate::model::CardId::from_uuid(accepted.agent.id.as_uuid())]
    );
}

#[test]
fn execution_delta_retirement_carries_scope_revision_closed_id_and_removed_agent() {
    let (mut registry, _, accepted, source, scope) = delta_pane_fixture();
    let before = registry.view_revision(&scope).unwrap();
    assert!(registry.retire_agent_process(&source, 3).unwrap());
    let (_, effects) = registry.execution_delta().unwrap();
    assert_eq!(
        effects.closed,
        vec![crate::model::CardId::from_uuid(accepted.agent.id.as_uuid())]
    );
    assert_eq!(effects.removed_agents, vec![accepted.agent.id]);
    assert!(effects.agents.is_empty());
    assert_eq!(
        effects.views,
        vec![crate::workspace_model::delta::ViewRevision {
            scope: scope.clone(),
            before: Some(before),
            after: Some(registry.view_revision(&scope).unwrap()),
        }]
    );
    assert!(effects.views[0].after.unwrap() > before);
    assert!(registry.execution_delta().unwrap().1.is_empty());
}

#[test]
fn execution_retirement_fences_a_delayed_seed_before_announcement() {
    use crate::workspace_model::views::Scope;

    let (mut execution, directory, accepted, source, original_scope) = delta_pane_fixture();
    let saved_pane = execution
        .view_snapshot(&original_scope)
        .unwrap()
        .0
        .unwrap()
        .panes
        .remove(0);
    let retired_pane = saved_pane.id;
    let mut window = execution.execution_connection().unwrap();
    let destination = ChannelId::new();
    window
        .apply(&ModelEdit::CreateChannel {
            id: destination,
            repository: directory.path().into(),
            title: "Delayed window seed".into(),
            title_source: Default::default(),
            checkout: None,
        })
        .unwrap();

    // Execution commits before announcing, so another WAL connection can
    // deliver an already queued seed from an independent window meanwhile.
    // The retirement must fence the card even in this other scope.
    assert!(execution.retire_agent_process(&source, 3).unwrap());
    let destination = Scope::Channel(destination);
    assert!(
        !window
            .apply(&ModelEdit::SeedView {
                scope: destination.clone(),
                panes: vec![saved_pane],
                closed: vec![],
            })
            .unwrap()
            .changed
    );
    assert!(
        window
            .view_snapshot(&destination)
            .unwrap()
            .0
            .unwrap()
            .panes
            .is_empty()
    );

    let (_, effects) = execution.execution_delta().unwrap();
    assert_eq!(effects.closed, vec![retired_pane]);
    assert_eq!(effects.removed_agents, vec![accepted.agent.id]);
    assert_eq!(effects.views.len(), 1);
    assert_eq!(effects.views[0].scope, original_scope);
    assert!(execution.execution_delta().unwrap().1.is_empty());
}

#[test]
fn execution_delta_rolls_back_with_failed_retirement() {
    let (mut registry, _, _, source, scope) = delta_pane_fixture();
    let before = registry.view_snapshot(&scope).unwrap();
    registry
        .db
        .execute_batch(
            "CREATE TEMP TRIGGER refuse_delta_close
            BEFORE UPDATE ON agents WHEN NEW.closed=1 BEGIN
            SELECT RAISE(ABORT,'delta fixture refuses close'); END;",
        )
        .unwrap();
    assert!(
        registry
            .retire_agent_process(&source, 3)
            .unwrap_err()
            .contains("delta fixture")
    );
    assert_eq!(registry.view_snapshot(&scope).unwrap(), before);
    assert!(registry.execution_delta().unwrap().1.is_empty());
    registry
        .db
        .execute_batch("DROP TRIGGER refuse_delta_close")
        .unwrap();
    assert!(registry.retire_agent_process(&source, 4).unwrap());
    assert!(!registry.execution_delta().unwrap().1.is_empty());
}

#[test]
fn execution_delta_rebinds_only_the_changed_scope_and_agent() {
    let (mut registry, _, accepted, source, scope) = delta_pane_fixture();
    registry.stop_agent_process(&source, 2).unwrap();
    registry.discard_execution_delta().unwrap();
    let before = registry.view_revision(&scope).unwrap();
    let HostedSession::Chat(previous) = source else {
        unreachable!()
    };
    let mut successor = previous.clone();
    successor.id = crate::model::TerminalId::new();
    assert!(
        registry
            .adopt_successor(&previous, &successor, None)
            .unwrap()
    );
    let (_, effects) = registry.execution_delta().unwrap();
    assert!(effects.closed.is_empty());
    assert!(effects.removed_agents.is_empty());
    assert_eq!(
        effects.views,
        vec![crate::workspace_model::delta::ViewRevision {
            scope: scope.clone(),
            before: Some(before),
            after: Some(registry.view_revision(&scope).unwrap()),
        }]
    );
    assert_eq!(
        effects.agents,
        vec![registry.agent(accepted.agent.id).unwrap()]
    );
    assert_eq!(
        effects.agents[0].session,
        Some(HostedSession::Chat(successor))
    );
}

/// Has the only pane of `scope` show `chat`, as a window saves it.
fn save_shown_chat(
    registry: &mut Registry,
    scope: &crate::workspace_model::views::Scope,
    chat: &crate::chat::Session,
) {
    let view = registry.view_snapshot(scope).unwrap().0.unwrap();
    let before = view.panes[0].clone();
    let mut pane = before.clone();
    pane.kind = crate::model::CardKind::Chat(chat.clone());
    registry
        .apply(&ModelEdit::ChangeView {
            scope: scope.clone(),
            expected_revision: view.revision,
            operation: uuid::Uuid::new_v4(),
            change: crate::workspace_model::views::Change::Update { before, pane },
        })
        .unwrap();
}

/// After a daemon restart a window reads a finished run's chat as saved
/// history, which names the new daemon. The agent keeps the process that ran
/// it, and the next run opens the conversation under another ID.
#[test]
fn an_agents_pane_follows_it_from_the_history_a_window_read() {
    use crate::{
        chat::{NativeContinuity, Session},
        model::CardKind,
        workspace_model::views::ManagedDisplayIndex,
    };
    // Whether the pane was left behind by a version that didn't have it follow.
    for left_behind in [false, true] {
        let HostedSession::Chat(mut ran) = source() else {
            unreachable!()
        };
        ran.native_continuity = NativeContinuity::RetainedClaudeActor {
            protocol: NativeContinuity::RETAINED_ACTOR_PROTOCOL,
        };
        let ran = &ran;
        let (mut registry, _, accepted, source, scope) =
            pane_fixture(HostedSession::Chat(ran.clone()));
        registry.stop_agent_process(&source, 2).unwrap();
        let mut proof = ran.proof.clone().unwrap();
        proof.host_incarnation = crate::model::HostIncarnation::new("restarted");
        let reader = Session {
            proof: Some(proof.clone()),
            native_continuity: NativeContinuity::ReconnectOnly,
            ..ran.clone()
        };
        save_shown_chat(&mut registry, &scope, &reader);
        let next = Session {
            id: crate::model::TerminalId::new(),
            proof: Some(proof),
            ..ran.clone()
        };
        let _ = registry.succeed(next.id, ran.id, None, |_| false).unwrap();
        assert!(registry.adopt_successor(ran, &next, None).unwrap());
        let admitted = |registry: &Registry| {
            let model = registry.model().unwrap();
            let agent = registry.agent(accepted.agent.id).unwrap();
            let pane = &registry.view_snapshot(&scope).unwrap().0.unwrap().panes[0];
            ManagedDisplayIndex::new(&model).permits_projection(&agent, pane)
        };
        if left_behind {
            save_shown_chat(&mut registry, &scope, &reader);
            assert!(!admitted(&registry));
            assert_eq!(registry.show_agents_in_panes_left_behind().unwrap(), 1);
        }
        let shown = registry.view_snapshot(&scope).unwrap().0.unwrap();
        assert_eq!(shown.panes[0].kind, CardKind::Chat(next.clone()));
        assert!(admitted(&registry));
        assert!(
            registry
                .model()
                .unwrap()
                .chat_pane_keeps_draft(shown.panes[0].id, &reader, &next)
        );
        assert_eq!(registry.show_agents_in_panes_left_behind().unwrap(), 0);

        // Another conversation, or one the agent never went on from, stays.
        let mut stranger = reader.clone();
        stranger.id = crate::model::TerminalId::new();
        let mut other = reader.clone();
        other.launch.session_id = Some("another-conversation".into());
        for shown in [stranger, other] {
            save_shown_chat(&mut registry, &scope, &shown);
            assert_eq!(registry.show_agents_in_panes_left_behind().unwrap(), 0);
            assert!(!admitted(&registry));
        }

        // A pane that can't be read doesn't keep others from following.
        save_shown_chat(&mut registry, &scope, &reader);
        let request = Submit {
            name: None,
            destination: Destination::New(accepted.agent.spec.clone()),
            prompt: "Read the fixture".into(),
            idempotency_key: "unreadable".into(),
        };
        let unreadable = registry.submit_agent(&Origin::User, &request, 3).unwrap();
        seed_agent_pane(&mut registry, &unreadable, &self::source());
        let broken = registry
            .db
            .execute(
                "UPDATE panes SET descriptor='{', resource=?2 WHERE id=?1",
                params![
                    unreadable.agent.id.to_string(),
                    crate::model::TerminalId::new().to_string()
                ],
            )
            .unwrap();
        assert_eq!(broken, 1);
        assert_eq!(registry.show_agents_in_panes_left_behind().unwrap(), 1);
        assert_eq!(registry.chat_pane_descriptor(next.id).unwrap(), Some(next));
    }
}

/// A window drops what is typed in a pane that shows another conversation, so
/// it has to know the next process of the same one, also after it missed one.
#[test]
fn an_agents_pane_keeps_its_draft_through_each_new_process() {
    let (mut registry, _, accepted, source, scope) = delta_pane_fixture();
    let HostedSession::Chat(first) = source else {
        unreachable!()
    };
    assert!(first.launch.session_id.is_some());
    let pane = crate::model::CardId::from_uuid(accepted.agent.id.as_uuid());
    let mut shown = vec![first.clone()];
    for at in 2..4 {
        let previous = shown.last().unwrap().clone();
        let mut next = previous.clone();
        next.id = crate::model::TerminalId::new();
        registry
            .stop_agent_process(&HostedSession::Chat(previous.clone()), at)
            .unwrap();
        assert!(registry.adopt_successor(&previous, &next, None).unwrap());
        let model = registry.model().unwrap();
        for earlier in &shown {
            assert!(model.chat_pane_keeps_draft(pane, earlier, &next));
        }
        let view = registry.view_snapshot(&scope).unwrap().0.unwrap();
        assert_eq!(view.chat_pane_successions.len(), shown.len());
        shown.push(next);
    }
    let mut other = first.clone();
    other.id = crate::model::TerminalId::new();
    let model = registry.model().unwrap();
    assert!(!model.chat_pane_keeps_draft(pane, &other, shown.last().unwrap()));
}

#[test]
fn a_managed_view_handoff_requires_exact_proof_in_both_directions() {
    use crate::model::{TerminalContinuity, TerminalSession};
    use crate::workspace_model::views::ManagedDisplayIndex;

    let (mut registry, _, accepted, source, scope) = delta_pane_fixture();
    let HostedSession::Chat(chat) = &source else {
        unreachable!()
    };
    let proof = chat.proof.clone().unwrap();
    let terminal = TerminalSession {
        id: TerminalId::new(),
        launch: chat.launch.terminal_recipe().unwrap(),
        continuity: TerminalContinuity::Live {
            host_session_id: proof.host_session_id,
            boot_id: proof.boot_id,
            host_incarnation: proof.host_incarnation,
        },
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        resume_hint: None,
        transcript_path: None,
    };
    let cli = HostedSession::Terminal(terminal.clone());
    let original_pane = registry
        .view_snapshot(&scope)
        .unwrap()
        .0
        .unwrap()
        .panes
        .remove(0);
    assert!(registry.handoff_agent_session(&source, &cli).is_err());
    registry.stop_agent_process(&source, 2).unwrap();

    let mut wrong = terminal.clone();
    wrong.launch.arguments.push("--another-launch".into());
    assert!(
        registry
            .handoff_agent_session(&source, &HostedSession::Terminal(wrong))
            .is_err()
    );
    assert!(registry.handoff_agent_session(&source, &cli).unwrap());

    let assert_projection = |registry: &Registry, expected: &HostedSession| {
        let model = registry.model().unwrap();
        let agent = registry.agent(accepted.agent.id).unwrap();
        let display = ManagedDisplayIndex::new(&model);
        let pane = display.resolve(&agent).unwrap().pane.unwrap();
        assert_eq!(pane.id, original_pane.id);
        assert_eq!(pane.width_fraction, original_pane.width_fraction);
        assert_eq!(agent.placement, scope);
        assert_eq!(agent.session.as_ref(), Some(expected));
        assert!(display.permits_projection(&agent, &pane));
        assert_eq!(registry.agent_run(accepted.run.id).unwrap(), accepted.run);
    };
    assert_projection(&registry, &cli);

    let mut resumed = chat.clone();
    resumed.id = terminal.id;
    let mut wrong = resumed.clone();
    wrong.proof.as_mut().unwrap().host_incarnation =
        crate::model::HostIncarnation::new("other-daemon");
    registry.stop_agent_process(&cli, 3).unwrap();
    assert!(
        registry
            .handoff_agent_session(&cli, &HostedSession::Chat(wrong))
            .is_err()
    );
    assert_projection(&registry, &cli);
    let mut wrong = resumed.clone();
    wrong.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    assert!(
        registry
            .handoff_agent_session(&cli, &HostedSession::Chat(wrong))
            .is_err()
    );
    assert_projection(&registry, &cli);
    // The terminal's exit can reach the saved view while the native
    // provider is still starting. Its recorded source still owns the pane.
    let live = registry
        .view_snapshot(&scope)
        .unwrap()
        .0
        .unwrap()
        .panes
        .remove(0);
    publish_console(&mut registry, &scope, &live, &ended_console(&live)).unwrap();
    let resumed = HostedSession::Chat(resumed);
    assert!(registry.handoff_agent_session(&cli, &resumed).unwrap());
    assert_projection(&registry, &resumed);
    assert!(!registry.handoff_agent_session(&cli, &resumed).unwrap());
    assert!(!registry.agent_process_ended(accepted.agent.id).unwrap());
}

#[test]
fn a_shared_codex_console_keeps_its_native_agent_and_requires_the_current_pair() {
    use crate::model::{CardId, CardKind, TerminalContinuity, TerminalSession};
    use crate::workspace_model::views::{ManagedDisplayIndex, Pane, Scope};

    let (mut registry, _directory, mut request) = fixture();
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.provider = Provider::Codex;
    let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let HostedSession::Chat(mut chat) = source() else {
        unreachable!()
    };
    chat.launch.provider = Provider::Codex;
    chat.launch.recipe.program = "codex".into();
    let native = HostedSession::Chat(chat.clone());
    registry
        .bind_agent(accepted.agent.id, None, native.clone())
        .unwrap();
    let scope = Scope::Channel(accepted.agent.channel().unwrap());
    let pane = Pane {
        id: CardId::from_uuid(accepted.agent.id.as_uuid()),
        title: "Codex fixture".into(),
        user_title: None,
        agent_title: None,
        width_fraction: 1.0,
        pending_terminal_start: false,
        kind: CardKind::Chat(chat.clone()),
        scope: None,
    };
    registry
        .apply(&ModelEdit::SeedView {
            scope: scope.clone(),
            panes: vec![pane.clone()],
            closed: vec![],
        })
        .unwrap();
    let proof = chat.proof.clone().unwrap();
    let console = TerminalSession {
        id: chat.id,
        launch: chat.launch.terminal_recipe().unwrap(),
        continuity: TerminalContinuity::Live {
            host_session_id: proof.host_session_id,
            boot_id: proof.boot_id,
            host_incarnation: proof.host_incarnation,
        },
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        resume_hint: None,
        transcript_path: None,
    };
    let mut unproved = console.clone();
    unproved.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: unproved.launch.clone(),
        last_exit: None,
    };
    assert!(
        registry
            .bind_handoff_console(&chat, None, &unproved, true)
            .is_err()
    );
    assert!(
        registry
            .bind_handoff_console(&chat, None, &console, false)
            .unwrap()
    );
    assert!(
        !registry
            .bind_handoff_console(&chat, None, &console, false)
            .unwrap()
    );
    let mut replacement = console.clone();
    replacement
        .launch
        .arguments
        .push("--fixture-replacement".into());
    assert!(
        registry
            .bind_handoff_console(&chat, None, &replacement, false)
            .is_err()
    );
    assert!(
        registry
            .bind_handoff_console(&chat, Some(&console), &replacement, false)
            .unwrap()
    );
    // A console that ended, and whose replacement never started, doesn't
    // stand in the way of the next one.
    let registry = std::sync::Mutex::new(registry);
    let ended = crate::host::chat::ended_codex_console(&registry, chat.id)
        .unwrap()
        .expect("no holder runs it");
    assert_eq!(ended, replacement);
    let mut registry = registry.into_inner().unwrap();
    replacement.launch.arguments.push("--fixture-next".into());
    assert!(
        registry
            .bind_handoff_console(&chat, Some(&ended), &replacement, false)
            .unwrap()
    );
    let model = registry.model().unwrap();
    let agent = registry.agent(accepted.agent.id).unwrap();
    assert_eq!(agent.session, Some(native));
    assert_eq!(agent.console, Some(replacement.clone()));
    let display = ManagedDisplayIndex::new(&model);
    assert!(display.permits_projection(&agent, &pane));
    let replaced = Pane {
        kind: CardKind::Terminal(console),
        ..pane.clone()
    };
    assert!(!display.permits_projection(&agent, &replaced));
    let terminal = Pane {
        kind: CardKind::Terminal(replacement.clone()),
        ..pane
    };
    assert!(display.permits_projection(&agent, &terminal));
    assert_eq!(
        registry.view_snapshot(&scope).unwrap().0.unwrap().panes[0].kind,
        CardKind::Chat(chat.clone()),
    );
    assert!(
        registry
            .bind_handoff_console(&chat, None, &replacement, true)
            .unwrap()
    );
    assert!(
        !registry
            .bind_handoff_console(&chat, None, &replacement, true)
            .unwrap()
    );
    assert_eq!(
        registry.view_snapshot(&scope).unwrap().0.unwrap().panes,
        vec![terminal]
    );
}

#[test]
fn unstarted_automation_close_requires_exact_failed_dispatch_and_no_custody() {
    for case in [
        "unstarted",
        "pending",
        "bound",
        "interactive",
        "newer_accepted",
        "newer_failed",
        "started",
        "interrupted",
        "unclaimed",
        "cancelled",
        "changed_run",
        "user_owned",
        "rollback",
    ] {
        let (mut registry, _directory, request) = fixture();
        let origin = if case == "user_owned" {
            Origin::User
        } else {
            Origin::Automation {
                id: uuid::Uuid::new_v4(),
            }
        };
        let accepted = registry.submit_agent(&origin, &request, 1).unwrap();
        // This model-only fixture installs the dispatch claim directly;
        // the private-daemon contract exercises the real claim/launcher.
        if case != "unclaimed" {
            registry
                .db
                .execute(
                    "INSERT INTO agent_dispatches(run, claimed_at) VALUES (?1, 2)",
                    [accepted.run.id.to_string()],
                )
                .unwrap();
        }
        let current = if case == "started" {
            registry
                .update_agent_run(
                    accepted.run.id,
                    accepted.run.revision,
                    Update::Started {
                        provider_key: "confirmed-provider-turn".into(),
                    },
                    3,
                )
                .unwrap()
        } else {
            accepted.run
        };
        let state = match case {
            "interrupted" => State::Interrupted,
            "cancelled" => State::Cancelled,
            _ => State::Failed,
        };
        let mut failed = registry
            .update_agent_run(
                current.id,
                current.revision,
                Update::Finished {
                    state,
                    result: ResultSummary {
                        diagnostic: Some("Original provider startup failure".into()),
                        ..Default::default()
                    },
                },
                4,
            )
            .unwrap();
        let expected_agent = registry.agent(accepted.agent.id).unwrap();
        match case {
            "pending" => registry
                .reserve_agent_launch(accepted.agent.id, &source())
                .unwrap(),
            "bound" => {
                registry
                    .bind_agent(accepted.agent.id, None, source())
                    .unwrap();
            }
            "interactive" => registry
                .claim_agent_interaction(accepted.agent.id, None)
                .unwrap(),
            "newer_accepted" | "newer_failed" => {
                let next = registry
                    .submit_agent(
                        &origin,
                        &Submit {
                            destination: Destination::Existing(accepted.agent.id),
                            idempotency_key: "newer-acceptance".into(),
                            ..request.clone()
                        },
                        5,
                    )
                    .unwrap();
                if case == "newer_failed" {
                    registry
                        .update_agent_run(
                            next.run.id,
                            next.run.revision,
                            Update::Finished {
                                state: State::Failed,
                                result: ResultSummary::default(),
                            },
                            6,
                        )
                        .unwrap();
                }
            }
            "changed_run" => failed.result.diagnostic = Some("Stale receipt".into()),
            "rollback" => registry.db.execute_batch("CREATE TRIGGER refuse_empty_close BEFORE UPDATE OF closed ON agents BEGIN SELECT RAISE(FAIL, 'fixture close failure'); END;").unwrap(),
            _ => {}
        }
        let before_agent = registry.agent(accepted.agent.id).unwrap();
        let before_run = registry.agent_run(current.id).unwrap();
        let before_model = registry.model().unwrap();
        let before_pending = registry.pending_agent_launch(accepted.agent.id).unwrap();
        let result = registry.close_unstarted_automation_agent(&expected_agent, &failed);
        assert_eq!(result.is_ok(), case == "unstarted", "{case}: {result:?}");
        if case == "unstarted" {
            assert!(registry.agent(accepted.agent.id).unwrap().closed);
        } else {
            assert_eq!(
                registry.agent(accepted.agent.id).unwrap(),
                before_agent,
                "{case}"
            );
            assert_eq!(registry.model().unwrap(), before_model, "{case}");
        }
        assert_eq!(
            registry.agent_run(current.id).unwrap(),
            before_run,
            "{case}"
        );
        assert_eq!(
            registry.pending_agent_launch(accepted.agent.id).unwrap(),
            before_pending,
            "{case}"
        );
    }
}

pub(super) fn source() -> HostedSession {
    HostedSession::Chat(crate::chat::Session {
        native_continuity: Default::default(),
        id: crate::model::TerminalId::new(),
        launch: crate::chat::Launch {
            provider: Provider::Claude,
            recipe: crate::model::LaunchRecipe {
                program: "claude".into(),
                arguments: Vec::new(),
                working_directory: "/fixture".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: Some(uuid::Uuid::new_v4().to_string()),
            draft_model: None,
        },
        proof: Some(crate::model::HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("host"),
            boot_id: crate::model::BootId::new("boot"),
            host_incarnation: crate::model::HostIncarnation::new("old"),
        }),
        terminal: None,
        owned_codex_listener: None,
    })
}

#[test]
fn removed_completed_previous_boot_execution_archives_without_borrowing_cleanup_authority() {
    use crate::daemon::holder_registry::{Kind, Process, Record};
    use crate::workspace_model::views::{Pane, Scope};
    for case in 0..14 {
        let archives = matches!(case, 0 | 8 | 11 | 13);
        let (mut registry, directory, request) = fixture();
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        let emptied = super::super::views::EmptiedView::plant(&mut registry);
        let HostedSession::Chat(mut current) = source() else {
            unreachable!()
        };
        current.native_continuity =
            crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
        let boot = current.proof.as_ref().unwrap().boot_id.clone();
        let mut historical = current.clone();
        historical.proof.as_mut().unwrap().boot_id = "previous-kernel-boot".into();
        historical.launch.session_id = None;
        if case == 1 {
            historical.proof.as_mut().unwrap().boot_id = boot.clone();
        }
        if case == 4 {
            historical
                .launch
                .recipe
                .arguments
                .push("different-recipe".into());
        }
        let original = HostedSession::Chat(historical.clone());
        registry
            .bind_agent(accepted.agent.id, None, original.clone())
            .unwrap();
        registry.fresh_agent_authority(&original).unwrap();
        if case != 2 {
            let started = registry
                .update_agent_run(
                    accepted.run.id,
                    accepted.run.revision,
                    Update::Started {
                        provider_key: "unit-fixture-confirmed-turn".into(),
                    },
                    2,
                )
                .unwrap();
            registry
                .update_agent_run(
                    accepted.run.id,
                    started.revision,
                    Update::Finished {
                        state: State::Succeeded,
                        result: ResultSummary {
                            text: "Preserve completed work".into(),
                            ..Default::default()
                        },
                    },
                    2,
                )
                .unwrap();
        }
        let actor = uuid::Uuid::new_v4();
        let owner = Record {
            version: 4,
            build: None,
            kind: Kind::Native,
            application: crate::instance::APPLICATION_ID.into(),
            boot: boot.clone(),
            terminal: current.id,
            holder: Process { pid: 42, start: 1 },
            root: Process { pid: 43, start: 2 },
        };
        let mut pending = current.clone();
        if matches!(case, 11 | 12) {
            pending.native_continuity = crate::chat::NativeContinuity::ReconnectOnly;
        }
        registry
            .register_pending_native_actor_ownership(
                actor,
                &owner,
                &pending,
                Err("unit fixture has no account authority"),
            )
            .unwrap();
        let ownership = registry.native_actor_ownership(actor).unwrap().unwrap();
        if case == 3 {
            registry
                .apply(&ModelEdit::SeedView {
                    scope: Scope::Channel(accepted.agent.channel().unwrap()),
                    panes: vec![Pane {
                        id: crate::model::CardId::from_uuid(accepted.agent.id.as_uuid()),
                        title: "Saved conversation".into(),
                        user_title: None,
                        agent_title: None,
                        pending_terminal_start: false,
                        width_fraction: 0.5,
                        kind: crate::model::CardKind::Chat(historical),
                        scope: None,
                    }],
                    closed: vec![],
                })
                .unwrap();
        }
        if case == 5 {
            let mut unrelated = current.clone();
            unrelated
                .launch
                .recipe
                .arguments
                .push("unrelated-owner".into());
            registry
                .fresh_agent_authority(&HostedSession::Chat(unrelated))
                .unwrap();
        }
        if case == 6 {
            let mut other = owner.clone();
            other.holder.start += 1;
            registry
                .register_pending_native_actor_ownership(
                    uuid::Uuid::new_v4(),
                    &other,
                    &current,
                    Err("unit fixture has no account authority"),
                )
                .unwrap();
        }
        if matches!(case, 8 | 11 | 12) {
            registry
                .fresh_agent_authority(&HostedSession::Chat(pending.clone()))
                .unwrap();
        }
        if case == 9 {
            let mut other = owner.clone();
            other.terminal = crate::model::TerminalId::new();
            let mut other_source = current.clone();
            other_source.id = other.terminal;
            let other_actor = uuid::Uuid::new_v4();
            registry
                .register_pending_native_actor_ownership(
                    other_actor,
                    &other,
                    &other_source,
                    Err("unit fixture has no account authority"),
                )
                .unwrap();
            registry
                .db
                .execute(
                    "UPDATE native_actor_ownerships SET actor=?1 WHERE actor=?2",
                    params![uuid::Uuid::new_v4().to_string(), other_actor.to_string()],
                )
                .unwrap();
        }
        if case == 13 {
            let mut later = owner.clone();
            later.terminal = crate::model::TerminalId::new();
            let mut later_source = current.clone();
            later_source.id = later.terminal;
            let later_actor = uuid::Uuid::new_v4();
            registry
                .register_pending_native_actor_ownership(
                    later_actor,
                    &later,
                    &later_source,
                    Err("unit fixture has no account authority"),
                )
                .unwrap();
            registry
                .db
                .execute(
                    r#"UPDATE native_actor_ownerships
                       SET ownership=replace(ownership,'"provider":"Claude"','"provider":"Later"')
                       WHERE actor=?1"#,
                    [later_actor.to_string()],
                )
                .unwrap();
        }
        if case == 7 {
            registry.db.execute_batch("CREATE TRIGGER reject_history_archive BEFORE UPDATE OF closed ON agents BEGIN SELECT RAISE(FAIL, 'fixture archive failure'); END;").unwrap();
        }
        let mut issued = vec![current.clone()];
        if case == 11 {
            issued.push(pending);
        }
        if case == 10 {
            let mut earlier = current.clone();
            earlier.proof.as_mut().unwrap().host_incarnation = "earlier-current-boot-owner".into();
            registry
                .fresh_agent_authority(&HostedSession::Chat(earlier.clone()))
                .unwrap();
            issued.push(earlier);
        }
        let before = registry.agent(accepted.agent.id).unwrap();
        let run = registry.agent_run(accepted.run.id).unwrap();
        let authority = registry
            .retained_agent_authority_source(current.id)
            .unwrap();
        // Archival looks for the conversation's pane in occupied views only.
        let result = emptied.unreadable_during(&mut registry, |registry| {
            registry.archive_previous_boot_execution(&ownership, &boot, &issued, &current)
        });
        match case {
            7 => assert!(
                result.unwrap_err().contains("fixture archive failure"),
                "case {case}"
            ),
            9 => assert_eq!(
                result.unwrap_err(),
                "Historical cleanup census key changed its actor identity",
                "case {case}"
            ),
            _ => assert_eq!(
                result.unwrap_or_else(|error| panic!("case {case}: {error}")),
                archives,
                "case {case}"
            ),
        }
        let mut expected = before.clone();
        expected.closed = archives;
        assert_eq!(
            registry.agent(accepted.agent.id).unwrap(),
            expected,
            "original descriptor preserved, case {case}"
        );
        assert_eq!(registry.agent_run(accepted.run.id).unwrap(), run);
        assert_eq!(
            registry
                .retained_agent_authority_source(current.id)
                .unwrap(),
            if matches!(case, 0 | 13) {
                None
            } else {
                authority
            }
        );
        assert_eq!(
            registry.native_actor_ownership(actor).unwrap().as_ref(),
            Some(&ownership)
        );
        assert!(
            registry.native_actor_retirement(actor).unwrap().is_none(),
            "archival is not retirement proof"
        );
        if case == 8 || case == 11 {
            // Production calls this only after verified helper retirement.
            // Archival itself retained the current source capability.
            registry
                .retire_agent_process(&HostedSession::Chat(current.clone()), 3)
                .unwrap();
            assert!(
                registry
                    .retained_agent_authority_source(current.id)
                    .unwrap()
                    .is_none()
            );
        }
        if case == 7 {
            // Remove only our injected fault after proving full rollback;
            // the normal reopen must still enforce the published layout.
            registry
                .db
                .execute_batch("DROP TRIGGER reject_history_archive;")
                .unwrap();
        }
        drop(registry);
        let registry = Registry::at(&directory.path().join("model.sqlite3"))
            .unwrap_or_else(|error| panic!("reopen case {case}: {error}"));
        assert_eq!(registry.agent(accepted.agent.id).unwrap(), expected);
        assert_eq!(registry.agent_run(accepted.run.id).unwrap(), run);
    }
}

#[test]
fn archived_history_resume_witness_rechecks_only_exact_retired_history() {
    use crate::daemon::holder_registry::{Kind, Process, Record};
    use crate::workspace_model::views::{Pane, Scope};
    use std::os::unix::fs::MetadataExt;
    // Typed durable-model qualification only. Runtime still requires the
    // independently authenticated private VerifiedRetirement and account.
    for pending_only in [false, true] {
        for case in 0..9 {
            let (mut registry, directory, request) = fixture();
            let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
            let emptied = super::super::views::EmptiedView::plant(&mut registry);
            let HostedSession::Chat(mut current) = source() else {
                unreachable!()
            };
            current.native_continuity =
                crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
            current.launch.recipe.working_directory = directory.path().into();
            let boot = current.proof.as_ref().unwrap().boot_id.clone();
            let mut historical = current.clone();
            historical.proof.as_mut().unwrap().boot_id = "previous-kernel-boot".into();
            historical.launch.session_id = None;
            registry
                .bind_agent(accepted.agent.id, None, HostedSession::Chat(historical))
                .unwrap();
            let started = registry
                .update_agent_run(
                    accepted.run.id,
                    accepted.run.revision,
                    Update::Started {
                        provider_key: "model-fixture-completed-turn".into(),
                    },
                    2,
                )
                .unwrap();
            registry
                .update_agent_run(
                    accepted.run.id,
                    started.revision,
                    Update::Finished {
                        state: State::Succeeded,
                        result: ResultSummary::default(),
                    },
                    3,
                )
                .unwrap();
            let metadata = std::fs::metadata(directory.path()).unwrap();
            let scope = crate::account::scope::LaunchAccountScope {
                provider: Provider::Claude,
                canonical_home: directory.path().canonicalize().unwrap(),
                device: metadata.dev(),
                inode: metadata.ino(),
                registered_id: None,
                purge_ids: vec![],
            };
            let actor = uuid::Uuid::new_v4();
            let owner = Record {
                version: 4,
                build: None,
                kind: Kind::Native,
                application: crate::instance::APPLICATION_ID.into(),
                boot: boot.clone(),
                terminal: current.id,
                holder: Process { pid: 42, start: 1 },
                root: Process { pid: 43, start: 2 },
            };
            let mut pending = current.clone();
            if pending_only {
                pending.native_continuity = crate::chat::NativeContinuity::ReconnectOnly;
            }
            registry
                .register_pending_native_actor_ownership(actor, &owner, &pending, Ok(&scope))
                .unwrap();
            registry
                .fresh_agent_authority(&HostedSession::Chat(pending.clone()))
                .unwrap();
            let ownership = registry.native_actor_ownership(actor).unwrap().unwrap();
            assert!(
                registry
                    .archive_previous_boot_execution(
                        &ownership,
                        &boot,
                        &[current.clone(), pending.clone()],
                        &current
                    )
                    .unwrap()
            );
            registry
                .commit_native_actor_retirement(
                    actor,
                    &owner,
                    &current,
                    Ok(&scope),
                    current.launch.session_id.as_deref(),
                )
                .unwrap();
            let retirement = registry.native_actor_retirement(actor).unwrap().unwrap();
            assert!(
                registry
                    .archived_history(&current, &ownership, &retirement, &boot)
                    .unwrap()
                    .is_none(),
                "current authority must retire separately"
            );
            registry
                .retire_agent_process(&HostedSession::Chat(current.clone()), 4)
                .unwrap();
            // The lookup searches occupied views only for the history's pane.
            let witness = emptied.unreadable_during(&mut registry, |registry| {
                registry
                    .archived_history(&current, &ownership, &retirement, &boot)
                    .unwrap()
                    .unwrap()
            });
            assert!(witness.matches(&current, &ownership, &retirement));
            match case {
                0 => {}
                1 => {
                    registry
                        .fresh_agent_authority(&HostedSession::Chat(current.clone()))
                        .unwrap();
                }
                2 => {
                    let mut agent = registry.agent(accepted.agent.id).unwrap();
                    agent.closed = false;
                    registry
                        .db
                        .execute(
                            "UPDATE agents SET closed=0,record=?1 WHERE id=?2",
                            params![encode(&agent).unwrap(), agent.id.to_string()],
                        )
                        .unwrap();
                }
                3 => {
                    let mut run = registry.agent_run(accepted.run.id).unwrap();
                    run.state = State::Running;
                    registry
                        .db
                        .execute(
                            "UPDATE agent_runs SET state='running',record=?1 WHERE id=?2",
                            params![encode(&run).unwrap(), run.id.to_string()],
                        )
                        .unwrap();
                }
                4 => {
                    registry
                        .apply(&ModelEdit::SeedView {
                            scope: Scope::Channel(accepted.agent.channel().unwrap()),
                            panes: vec![Pane {
                                id: crate::model::CardId::new(),
                                title: "Restored history".into(),
                                user_title: None,
                                agent_title: None,
                                pending_terminal_start: false,
                                width_fraction: 0.5,
                                kind: crate::model::CardKind::Chat(current.clone()),
                                scope: None,
                            }],
                            closed: vec![],
                        })
                        .unwrap();
                }
                5 => {
                    registry
                        .db
                        .execute(
                            "DELETE FROM native_actor_retirements WHERE actor=?1",
                            [actor.to_string()],
                        )
                        .unwrap();
                }
                6 => {
                    registry
                        .db
                        .execute("UPDATE metadata SET sequence=sequence+1", [])
                        .unwrap();
                }
                7 | 8 => {
                    let mut other = owner.clone();
                    other.holder.start += 1;
                    let mut other_source = pending.clone();
                    if case == 8 {
                        other.terminal = crate::model::TerminalId::new();
                        other_source.id = other.terminal;
                    }
                    registry
                        .register_pending_native_actor_ownership(
                            uuid::Uuid::new_v4(),
                            &other,
                            &other_source,
                            Ok(&scope),
                        )
                        .unwrap();
                }
                _ => unreachable!(),
            }
            assert_eq!(
                registry.recheck_archived_history(&witness).is_ok(),
                case == 0 || case == 6,
                "pending_only={pending_only} case={case}"
            );
        }
    }
}

#[test]
fn startup_preserves_only_exact_helper_proven_run_and_session_pairs() {
    for mismatch in 0..6 {
        let (mut registry, _directory, request) = fixture();
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        // A claimed run may have reached its provider; only an unclaimed
        // one is proved unsent, and waits instead.
        assert!(registry.claim_agent_dispatch(&accepted, 1).unwrap());
        let mut source = source();
        let HostedSession::Chat(chat) = &mut source else {
            unreachable!()
        };
        chat.native_continuity = crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
        assert!(chat.has_valid_native_continuity());
        registry
            .bind_agent(accepted.agent.id, None, source.clone())
            .unwrap();
        let mut retained = source.clone();
        let HostedSession::Chat(chat) = &mut retained else {
            unreachable!()
        };
        let mut run = accepted.run.id;
        match mismatch {
            0 => {}
            1 => run = RunId::new(),
            2 => {
                chat.proof.as_mut().unwrap().host_incarnation =
                    crate::model::HostIncarnation::new("stale")
            }
            3 => {
                chat.launch
                    .recipe
                    .environment
                    .insert("CLAUDE_CONFIG_DIR".into(), "/other-account".into());
            }
            4 => chat.native_continuity = Default::default(),
            5 => chat.launch.session_id = Some(uuid::Uuid::new_v4().to_string()),
            _ => unreachable!(),
        }
        registry
            .interrupt_unproven_agent_runs_except(
                2,
                &Retained {
                    runs: vec![(run, retained.clone())],
                    actors: vec![retained],
                    ..Retained::default()
                },
            )
            .unwrap();
        assert_eq!(
            registry.agent_run(accepted.run.id).unwrap().state,
            if mismatch == 0 {
                State::Accepted
            } else {
                State::Interrupted
            },
            "retained mismatch case {mismatch}"
        );
        if mismatch == 0 {
            registry.interrupt_unproven_agent_runs(3).unwrap();
            assert_eq!(
                registry.agent_run(accepted.run.id).unwrap().state,
                State::Interrupted
            );
        }
    }
}

#[test]
fn legacy_open_presentation_close_preflight_is_read_only_and_repeats_commit_predicate() {
    let (mut registry, _directory, accepted, pane) = console_pane_fixture();
    let scope = crate::workspace_model::views::Scope::Channel(accepted.agent.channel().unwrap());
    registry
        .apply(&ModelEdit::SeedView {
            scope: scope.clone(),
            panes: vec![ended_console(&pane)],
            closed: vec![],
        })
        .unwrap();
    let agent = registry.agent(accepted.agent.id).unwrap();
    assert!(!agent.closed);
    let before = registry.model().unwrap();
    let run = registry.agent_run(accepted.run.id).unwrap();
    assert!(
        registry
            .preflight_agent_close(&Origin::User, agent.id)
            .unwrap_err()
            .contains("historical generation proof")
    );
    assert!(
        registry
            .preflight_agent_retirement(agent.session.as_ref().unwrap())
            .unwrap_err()
            .contains("historical generation proof")
    );
    assert_eq!(registry.model().unwrap(), before);
    assert_eq!(registry.agent_run(accepted.run.id).unwrap(), run);
    assert_eq!(registry.agent(agent.id).unwrap(), agent);
    registry
        .apply(&ModelEdit::ChangeView {
            scope: scope.clone(),
            expected_revision: registry.view_revision(&scope).unwrap(),
            operation: uuid::Uuid::new_v4(),
            change: crate::workspace_model::views::Change::Remove { id: pane.id },
        })
        .unwrap();
    assert_eq!(
        registry
            .preflight_agent_close(&Origin::User, agent.id)
            .unwrap(),
        agent
    );
    registry
        .preflight_agent_retirement(agent.session.as_ref().unwrap())
        .unwrap();
}

fn closed_pane_fixture() -> (
    Registry,
    tempfile::TempDir,
    Accepted,
    crate::workspace_model::views::Pane,
) {
    let (mut registry, directory, request) = fixture();
    let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let session = source();
    registry
        .bind_agent(accepted.agent.id, None, session.clone())
        .unwrap();
    let started = registry
        .update_agent_run(
            accepted.run.id,
            accepted.run.revision,
            Update::Started {
                provider_key: "confirmed".into(),
            },
            2,
        )
        .unwrap();
    registry
        .update_agent_run(
            accepted.run.id,
            started.revision,
            Update::Finished {
                state: State::Succeeded,
                result: ResultSummary {
                    text: "Preserved review report".into(),
                    ..Default::default()
                },
            },
            3,
        )
        .unwrap();
    let HostedSession::Chat(session) = session else {
        unreachable!()
    };
    let pane = crate::workspace_model::views::Pane {
        id: crate::model::CardId::from_uuid(accepted.agent.id.as_uuid()),
        title: "Review".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.5,
        kind: crate::model::CardKind::Chat(session),
        scope: None,
    };
    (registry, directory, accepted, pane)
}

/// Only a helper that had the recorded console itself can say that it ended.
#[test]
fn only_the_helper_that_had_a_console_drops_it() {
    use crate::{
        chat::Session,
        model::{CardKind, HostIncarnation, TerminalContinuity, TerminalSession},
    };
    let (mut registry, _directory, accepted, mut pane) = closed_pane_fixture();
    let id = accepted.agent.id;
    let bound = registry.agent(id).unwrap().session.unwrap();
    let HostedSession::Chat(alone) = &bound else {
        unreachable!()
    };
    let opened_by = |incarnation: Option<&str>| {
        let mut proof = alone.proof.clone().unwrap();
        if let Some(incarnation) = incarnation {
            proof.host_incarnation = HostIncarnation::new(incarnation);
        }
        let mut launch = alone.launch.recipe.clone();
        launch.arguments = vec!["agent".into(), "console".into(), id.to_string()];
        TerminalSession {
            id: alone.id,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            launch,
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::Live {
                host_session_id: proof.host_session_id,
                boot_id: proof.boot_id,
                host_incarnation: proof.host_incarnation,
            },
        }
    };
    let with = |console: TerminalSession| Session {
        terminal: Some(Box::new(console)),
        ..alone.clone()
    };
    let console = opened_by(None);
    registry
        .bind_agent_console(id, &bound, console.clone())
        .unwrap();
    pane.kind = CardKind::Terminal(console.clone());
    registry
        .apply(&ModelEdit::SeedView {
            scope: accepted.agent.placement.clone(),
            panes: vec![pane],
            closed: vec![],
        })
        .unwrap();

    let mut unrelated = with(console.clone());
    unrelated.launch.recipe.program = "/another/provider".into();
    for (retained, released) in [
        // It never had one, had another, or runs another provider.
        (vec![alone.clone()], alone.clone()),
        (
            vec![alone.clone(), with(opened_by(Some("another daemon")))],
            alone.clone(),
        ),
        (vec![unrelated], alone.clone()),
        // It has one.
        (vec![with(console.clone())], with(console.clone())),
    ] {
        let retained: Vec<_> = retained.into_iter().map(HostedSession::Chat).collect();
        assert!(
            !registry
                .drop_released_console(&retained, &released)
                .unwrap()
        );
        assert_eq!(registry.agent(id).unwrap().console, Some(console.clone()));
    }
    let mut other = opened_by(None);
    other.launch.arguments.push("--other".into());
    for named in [None, Some(Box::new(other))] {
        let successor = Session {
            terminal: named,
            ..alone.clone()
        };
        let refused = registry
            .adopt_authenticated_agent_session(
                std::slice::from_ref(&bound),
                &HostedSession::Chat(successor),
            )
            .unwrap_err();
        assert!(refused.contains("does not match"), "{refused}");
    }

    let retained = [bound.clone(), HostedSession::Chat(with(console))];
    assert!(registry.drop_released_console(&retained, alone).unwrap());
    let agent = registry.agent(id).unwrap();
    assert_eq!((agent.console, agent.session), (None, Some(bound.clone())));
    let model = registry.model().unwrap();
    let mut panes = model.views.iter().flat_map(|view| &view.panes);
    assert_eq!(panes.next().unwrap().kind, CardKind::Chat(alone.clone()));
}

fn console_pane_fixture() -> (
    Registry,
    tempfile::TempDir,
    Accepted,
    crate::workspace_model::views::Pane,
) {
    use crate::model::{TerminalContinuity, TerminalSession};
    let (mut registry, directory, accepted, mut pane) = closed_pane_fixture();
    let retained = registry.agent(accepted.agent.id).unwrap().session.unwrap();
    let HostedSession::Chat(chat) = &retained else {
        unreachable!()
    };
    let proof = chat.proof.clone().unwrap();
    let console = TerminalSession {
        id: chat.id,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        launch: chat.launch.recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::Live {
            host_session_id: proof.host_session_id,
            boot_id: proof.boot_id,
            host_incarnation: proof.host_incarnation,
        },
    };
    registry
        .bind_agent_console(accepted.agent.id, &retained, console.clone())
        .unwrap();
    pane.kind = crate::model::CardKind::Terminal(console);
    (registry, directory, accepted, pane)
}
fn publish_console(
    registry: &mut Registry,
    scope: &crate::workspace_model::views::Scope,
    before: &crate::workspace_model::views::Pane,
    pane: &crate::workspace_model::views::Pane,
) -> Result<super::super::Applied, String> {
    registry.apply(&ModelEdit::ChangeView {
        scope: scope.clone(),
        expected_revision: registry.view_revision(scope)?,
        operation: uuid::Uuid::new_v4(),
        change: crate::workspace_model::views::Change::Update {
            before: before.clone(),
            pane: pane.clone(),
        },
    })
}
fn ended_console(
    pane: &crate::workspace_model::views::Pane,
) -> crate::workspace_model::views::Pane {
    let mut ended = pane.clone();
    let crate::model::CardKind::Terminal(session) = &mut ended.kind else {
        unreachable!()
    };
    session.continuity = crate::model::TerminalContinuity::RelaunchAvailable {
        recipe: session.launch.clone(),
        last_exit: Some(crate::model::TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 4,
        }),
    };
    ended
}

/// A message to `agent`, bound to `source`, and the run it becomes.
pub(super) fn message_run(
    registry: &mut Registry,
    agent: &Agent,
    source: &HostedSession,
    now: u64,
) -> (crate::agent_execution::mailbox::Message, Accepted) {
    use crate::agent_execution::mailbox::{Message, Party, State as Mail};
    let lineage = crate::agent_execution::Lineage(source.id());
    let message = Message {
        id: crate::model::MessageId::new(),
        from: Party::user(),
        to: Party {
            lineage: Some(lineage),
            session: Some(source.id()),
            title: None,
            device: None,
        },
        reply_to: None,
        body: "Check the tests too".into(),
        wait_until_ms: None,
        state: Mail::Pending,
        created_ms: now,
    };
    registry.post_message(&message).unwrap();
    let handoff = hand_message(registry, agent, source, &message, now);
    let MessageHandoff::Accepted(accepted) = handoff else {
        panic!("the pending message becomes a run: {handoff:?}");
    };
    (message, *accepted)
}

/// A pending message to `agent`, bound to `source`, as `message_run`
/// leaves it, without handing it over.
fn pending_message(
    registry: &mut Registry,
    source: &HostedSession,
    body: &str,
    now: u64,
) -> crate::agent_execution::mailbox::Message {
    use crate::agent_execution::mailbox::{Message, Party, State as Mail};
    let message = Message {
        id: crate::model::MessageId::new(),
        from: Party::user(),
        to: Party {
            lineage: Some(crate::agent_execution::Lineage(source.id())),
            session: Some(source.id()),
            title: None,
            device: None,
        },
        reply_to: None,
        body: body.into(),
        wait_until_ms: None,
        state: Mail::Pending,
        created_ms: now,
    };
    registry.post_message(&message).unwrap();
    message
}

/// Hands `message` to `agent` as the courier does.
fn hand_message(
    registry: &mut Registry,
    agent: &Agent,
    source: &HostedSession,
    message: &crate::agent_execution::mailbox::Message,
    now: u64,
) -> MessageHandoff {
    let request = Submit {
        name: None,
        destination: Destination::Existing(agent.id),
        prompt: message.body.clone(),
        idempotency_key: format!("{}{}", super::super::MESSAGE_RUN_KEY, message.id),
    };
    registry
        .hand_message_to_agent(message.id, source.id(), &agent.origin, &request, false, now)
        .unwrap()
}

/// An agent bound to a provider, whose first run is in a turn.
pub(super) fn agent_in_a_turn(
    registry: &mut Registry,
    request: &Submit,
) -> (Accepted, HostedSession) {
    let accepted = registry.submit_agent(&Origin::User, request, 1).unwrap();
    let mut source = source();
    if let HostedSession::Chat(chat) = &mut source {
        chat.launch.provider = accepted.agent.spec.provider;
    }
    registry
        .bind_agent(accepted.agent.id, None, source.clone())
        .unwrap();
    registry.register_agent_authority(&source).unwrap();
    registry
        .update_agent_run(
            accepted.run.id,
            accepted.run.revision,
            Update::Started {
                provider_key: "turn".into(),
            },
            2,
        )
        .unwrap();
    (accepted, source)
}

pub(super) fn follow_up(agent: AgentId, key: &str) -> Submit {
    Submit {
        name: None,
        destination: Destination::Existing(agent),
        prompt: format!("Follow up {key}"),
        idempotency_key: key.into(),
    }
}

/// A follow-up that interrupts goes next. What waited unsent keeps its order
/// behind it, for a daemon that starts later too, and the run the provider
/// has keeps its place.
#[test]
fn an_interrupting_follow_up_goes_ahead_of_what_waits() {
    let (mut registry, directory, spawn) = fixture();
    let (head, source) = agent_in_a_turn(&mut registry, &spawn);
    let agent = head.agent.id;
    let (_, message) = message_run(&mut registry, &head.agent, &source, 5);
    let prompt = registry
        .submit_agent(&Origin::User, &follow_up(agent, "waiting"), 6)
        .unwrap();
    let request = follow_up(agent, "correction");
    let correction = registry
        .submit_agent_next(&Origin::User, &request, 7)
        .unwrap();
    let order = |registry: &Registry| -> Vec<_> {
        registry
            .unfinished_agent_runs(agent)
            .unwrap()
            .iter()
            .map(|run| run.id)
            .collect()
    };
    let expected = [
        head.run.id,
        correction.run.id,
        message.run.id,
        prompt.run.id,
    ];
    assert_eq!(order(&registry), expected);
    assert_eq!(
        registry.run_ahead_of(correction.run.id).unwrap(),
        Some(head.run.id)
    );
    // The same request again is the same run, in the same place.
    let again = registry
        .submit_agent_next(&Origin::User, &request, 8)
        .unwrap();
    assert_eq!((again.run.id, again.created), (correction.run.id, false));
    assert_eq!(order(&registry), expected);

    // Of two that interrupt, the later was meant to be read first.
    let later = registry
        .submit_agent_next(&Origin::User, &follow_up(agent, "later"), 9)
        .unwrap();
    drop(registry);
    let registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    assert_eq!(
        order(&registry),
        [
            head.run.id,
            later.run.id,
            correction.run.id,
            message.run.id,
            prompt.run.id,
        ]
    );
}

#[test]
fn messages_and_follow_ups_become_runs_in_the_order_they_were_accepted() {
    use crate::agent_execution::mailbox::State as Mail;
    let (mut registry, _directory, request) = fixture();
    let (first, source) = agent_in_a_turn(&mut registry, &request);
    let agent = &first.agent;
    // Two messages wait to be handed over, as when the courier has not
    // reached them yet.
    let earlier = pending_message(&mut registry, &source, "First", 3);
    let later = pending_message(&mut registry, &source, "Second", 3);

    // The later message waits behind the earlier one.
    assert!(matches!(
        hand_message(&mut registry, agent, &source, &later, 4),
        MessageHandoff::Behind
    ));
    assert_eq!(message_state(&registry, &later), Mail::Pending);
    // So does a client's follow-up accepted after both, unaccepted.
    let before = registry.model().unwrap();
    assert_eq!(
        registry
            .submit_agent(&Origin::User, &follow_up(agent.id, "after"), 4)
            .unwrap_err()
            .to_string(),
        EARLIER_MESSAGES
    );
    assert_eq!(registry.model().unwrap(), before);

    let MessageHandoff::Accepted(m1) = hand_message(&mut registry, agent, &source, &earlier, 5)
    else {
        panic!("the earlier message goes first");
    };
    let MessageHandoff::Accepted(m2) = hand_message(&mut registry, agent, &source, &later, 6)
    else {
        panic!("then the later one");
    };
    let prompt = registry
        .submit_agent(&Origin::User, &follow_up(agent.id, "after"), 7)
        .unwrap();
    let order: Vec<_> = registry
        .unfinished_agent_runs(agent.id)
        .unwrap()
        .into_iter()
        .map(|run| run.id)
        .collect();
    // Each starts only once every run accepted before it has ended.
    assert_eq!(order, [first.run.id, m1.run.id, m2.run.id, prompt.run.id]);
}

#[test]
fn a_follow_up_waits_only_for_messages_its_agent_takes_as_runs() {
    let (mut registry, _directory, mut request) = fixture();
    let (first, source) = agent_in_a_turn(&mut registry, &request);
    // A second open agent in the same lineage: a message to it names no
    // one agent, so it arrives as a message, never as a run.
    request.idempotency_key = "second".into();
    let second = registry.submit_agent(&Origin::User, &request, 2).unwrap();
    let other = self::source();
    registry
        .bind_agent(second.agent.id, None, other.clone())
        .unwrap();
    registry
        .db
        .execute(
            "INSERT INTO session_lineages(session_id, lineage) VALUES (?1, ?2)",
            params![other.id().to_string(), source.id().to_string()],
        )
        .unwrap();
    let agent = registry.agent(first.agent.id).unwrap();
    assert!(!registry.takes_messages_as_runs(&agent).unwrap());
    pending_message(&mut registry, &source, "For the lineage", 3);

    let queued = registry
        .submit_agent(&Origin::User, &follow_up(agent.id, "not-held"), 4)
        .unwrap();
    assert!(registry.agent_run_is_queued(queued.run.id).unwrap());

    // Once the lineage has only that agent, the message is its run to
    // take, and a follow-up waits for it.
    registry
        .db
        .execute(
            "UPDATE agents SET closed = 1 WHERE id = ?1",
            [second.agent.id.to_string()],
        )
        .unwrap();
    assert!(registry.takes_messages_as_runs(&agent).unwrap());
    assert_eq!(
        registry
            .submit_agent(&Origin::User, &follow_up(agent.id, "held"), 5)
            .unwrap_err()
            .to_string(),
        EARLIER_MESSAGES
    );
}

#[test]
fn a_withdrawn_message_run_gives_its_message_back() {
    use crate::agent_execution::mailbox::State as Mail;
    let (mut registry, _directory, request) = fixture();
    let (first, source) = agent_in_a_turn(&mut registry, &request);
    let (message, queued) = message_run(&mut registry, &first.agent, &source, 3);
    assert_eq!(message_state(&registry, &message), Mail::Delivered);
    // As an interrupt withdraws the prompts waiting behind the run.
    registry
        .update_agent_run(
            queued.run.id,
            queued.run.revision,
            Update::Finished {
                state: State::Cancelled,
                result: Default::default(),
            },
            4,
        )
        .unwrap();
    assert_eq!(
        message_state(&registry, &message),
        Mail::Pending,
        "the message was never sent, so it still arrives"
    );
}

/// A daemon that frames messages in other words than the one that made
/// a message's run still finds that run, rather than refusing the key.
#[test]
fn a_message_run_is_found_by_its_message_whatever_its_prompt_says() {
    let (mut registry, _directory, request) = fixture();
    let (first, source) = agent_in_a_turn(&mut registry, &request);
    let (message, queued) = message_run(&mut registry, &first.agent, &source, 3);
    let reworded = Submit {
        name: None,
        destination: Destination::Existing(first.agent.id),
        prompt: format!("{} (framed differently)", message.body),
        idempotency_key: format!("{}{}", super::super::MESSAGE_RUN_KEY, message.id),
    };
    let found = registry
        .previous_agent_acceptance(&first.agent.origin, &reworded)
        .unwrap()
        .expect("the message's run");
    assert_eq!(found.run.id, queued.run.id);
    // Only the prompt: another destination is other work.
    let elsewhere = Submit {
        destination: Destination::Existing(AgentId::new()),
        ..reworded
    };
    assert!(
        registry
            .previous_agent_acceptance(&first.agent.origin, &elsewhere)
            .is_err()
    );
    // Any other key still requires the same request.
    let changed = Submit {
        prompt: "Something else".into(),
        ..request.clone()
    };
    assert!(
        registry
            .previous_agent_acceptance(&Origin::User, &changed)
            .is_err()
    );
}

/// A session's follow-up is kept under its session, but the caller's
/// key alone still names it: a retry from another session of the same
/// lineage, or of one an older daemon kept as it came, finds that run.
#[test]
fn a_follow_up_is_found_by_its_callers_key_from_any_session() {
    use crate::agent_execution::owner_run_key;
    let (mut registry, _directory, request) = fixture();
    let (first, _) = agent_in_a_turn(&mut registry, &request);
    let origin = &first.agent.origin;
    let (sent, relaunched) = (TerminalId::new(), TerminalId::new());
    let follow_up = |key: String| Submit {
        name: None,
        destination: Destination::Existing(first.agent.id),
        prompt: "Build on the review".into(),
        idempotency_key: key,
    };
    let long = "k".repeat(240);
    for (kept, key) in [
        (owner_run_key(sent, "follow-up"), "follow-up"),
        // As a daemon from before runs kept their session accepted it.
        ("older".to_owned(), "older"),
        (owner_run_key(sent, &long), long.as_str()),
        (long.replace('k', "o"), &*long.replace('k', "o")),
    ] {
        let accepted = registry.submit_agent(origin, &follow_up(kept), 3).unwrap();
        assert!(accepted.created);
        let retried = follow_up(owner_run_key(relaunched, key));
        let found = registry
            .previous_agent_acceptance(origin, &retried)
            .unwrap()
            .unwrap_or_else(|| panic!("the run of {key}"));
        assert_eq!(found.run.id, accepted.run.id);
        let again = registry.submit_agent(origin, &retried, 4).unwrap();
        assert_eq!((again.run.id, again.created), (accepted.run.id, false));
    }
    // Only the caller's key: another key is another request, and the
    // same key with other words is refused as before.
    assert!(
        registry
            .previous_agent_acceptance(origin, &follow_up(owner_run_key(relaunched, "up")))
            .unwrap()
            .is_none()
    );
    let mut reworded = follow_up(owner_run_key(relaunched, "follow-up"));
    reworded.prompt = "Something else".into();
    assert!(
        registry
            .previous_agent_acceptance(origin, &reworded)
            .is_err()
    );
    // Nor across lineages.
    assert!(
        registry
            .previous_agent_acceptance(
                &Origin::Child {
                    parent: crate::agent_execution::Lineage(relaunched)
                },
                &follow_up(owner_run_key(relaunched, "follow-up"))
            )
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_message_waits_for_a_free_agent_slot_then_becomes_a_run() {
    use crate::agent_execution::mailbox::State as Mail;
    let (mut registry, _directory, mut request) = fixture();
    let (accepted, source) = agent_in_a_turn(&mut registry, &request);
    let run = registry.agent_run(accepted.run.id).unwrap();
    registry
        .update_agent_run(
            run.id,
            run.revision,
            Update::Finished {
                state: State::Succeeded,
                result: Default::default(),
            },
            2,
        )
        .unwrap();
    // Other agents of the same owner take every slot.
    let mut others = Vec::new();
    for index in 0..concurrency::DEFAULT_TOTAL {
        request.idempotency_key = format!("other-{index}");
        others.push(registry.submit_agent(&Origin::User, &request, 3).unwrap());
    }

    let message = pending_message(&mut registry, &source, "When you can", 4);
    let before = registry.model().unwrap();
    assert!(matches!(
        hand_message(&mut registry, &accepted.agent, &source, &message, 5),
        MessageHandoff::NoSlot
    ));
    assert_eq!(message_state(&registry, &message), Mail::Pending);
    assert_eq!(registry.model().unwrap(), before, "nothing was accepted");

    let other = &others[0];
    registry
        .update_agent_run(
            other.run.id,
            other.run.revision,
            Update::Finished {
                state: State::Cancelled,
                result: Default::default(),
            },
            6,
        )
        .unwrap();
    let MessageHandoff::Accepted(run) =
        hand_message(&mut registry, &accepted.agent, &source, &message, 7)
    else {
        panic!("a freed slot takes the message");
    };
    assert_eq!(run.agent.id, accepted.agent.id);
    assert_eq!(message_state(&registry, &message), Mail::Delivered);
}

/// A follow-up isn't lost to its caller because every slot is taken: it waits
/// without one, with what comes after it, and takes one once it is free.
#[test]
fn a_follow_up_waits_for_a_free_agent_slot() {
    let (mut registry, directory, mut request) = fixture();
    let idle = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    finish_capacity_run(&mut registry, &idle);
    let mut others = Vec::new();
    for index in 0..concurrency::DEFAULT_TOTAL {
        request.idempotency_key = format!("other-{index}");
        others.push(registry.submit_agent(&Origin::User, &request, 3).unwrap());
    }
    let submit = |registry: &mut Registry, key: &str| {
        registry
            .submit_agent_with_spec(
                &Origin::User,
                &follow_up(idle.agent.id, key),
                Selection {
                    waits_for_slot: true,
                    ..Default::default()
                },
                None,
                4,
            )
            .unwrap()
    };
    let first = submit(&mut registry, "first");
    let second = submit(&mut registry, "second");
    for waiting in [&first, &second] {
        assert_eq!(waiting.run.state, State::Accepted);
        assert_eq!(
            waiting.run.result.diagnostic.as_deref(),
            Some(crate::agent_execution::WAITS_FOR_SLOT)
        );
    }
    let retry = submit(&mut registry, "first");
    assert!(!retry.created);
    assert_eq!(retry.run, first.run);
    assert!(!registry.take_agent_slot(first.run.id, 5).unwrap());
    // Nor is either sent without one, whoever asks, as an agent's console or
    // a finished sign-in does for the run it accepted.
    for waiting in [&first, &second] {
        assert!(!registry.claim_agent_dispatch(waiting, 5).unwrap());
        assert!(registry.agent_run_is_queued(waiting.run.id).unwrap());
    }

    // What waits is not among the holders.
    request.idempotency_key = "one-more".into();
    let AcceptanceError::LimitReached(refusal) = registry
        .submit_agent(&Origin::User, &request, 5)
        .unwrap_err()
    else {
        panic!("one that doesn't wait is refused");
    };
    assert_eq!(refusal.running, concurrency::DEFAULT_TOTAL);
    assert!(
        refusal
            .holders
            .iter()
            .all(|holder| holder.agent != idle.agent.id)
    );

    // The courier finds it, after a restart too.
    drop(registry);
    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    assert!(
        registry
            .queued_agent_runs()
            .unwrap()
            .iter()
            .any(|queued| queued.run.id == first.run.id)
    );
    finish_capacity_run(&mut registry, &others[0]);
    assert!(registry.take_agent_slot(first.run.id, 6).unwrap());
    for waiting in [&first, &second] {
        let run = registry.agent_run(waiting.run.id).unwrap();
        assert_eq!(run.result.diagnostic, None);
    }
    let ready = Accepted {
        run: registry.agent_run(first.run.id).unwrap(),
        ..first.clone()
    };
    assert!(registry.claim_agent_dispatch(&ready, 6).unwrap());
    // It holds the slot it took, so the next is refused again.
    assert!(matches!(
        registry
            .submit_agent(&Origin::User, &request, 6)
            .unwrap_err(),
        AcceptanceError::LimitReached(_)
    ));
}

fn waiting_agent(
    registry: &mut Registry,
    origin: &Origin,
    request: &Submit,
    key: &str,
) -> Result<Accepted, AcceptanceError> {
    registry.submit_agent_with_spec(
        origin,
        &Submit {
            idempotency_key: key.into(),
            ..request.clone()
        },
        Selection {
            waits_for_slot: true,
            ..Default::default()
        },
        None,
        4,
    )
}

/// A new agent waits as a follow-up does, over a restart too, and holds
/// neither a slot nor an update meanwhile. An automation's run is its
/// schedule's to start again.
#[test]
fn a_new_agent_waits_for_a_free_agent_slot() {
    let (mut registry, directory, request) = fixture();
    registry.use_concurrency(concurrency::Setting::fixed(1));
    let holder = waiting_agent(&mut registry, &Origin::User, &request, "holder").unwrap();
    assert_eq!(holder.run.result.diagnostic, None);
    assert_eq!(registry.agent_update_holds(None).unwrap().len(), 1);
    let new = waiting_agent(&mut registry, &Origin::User, &request, "new").unwrap();
    assert_eq!(
        new.run.result.diagnostic.as_deref(),
        Some(crate::agent_execution::WAITS_FOR_SLOT)
    );
    let automation = Origin::Automation {
        id: uuid::Uuid::new_v4(),
    };
    assert!(matches!(
        waiting_agent(&mut registry, &automation, &request, "scheduled"),
        Err(AcceptanceError::LimitReached(_))
    ));
    assert!(!registry.take_agent_slot(new.run.id, 5).unwrap());

    drop(registry);
    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    registry.use_concurrency(concurrency::Setting::fixed(1));
    finish_capacity_run(&mut registry, &holder);
    assert_eq!(registry.agent_update_holds(None).unwrap(), []);
    let queued = registry.queued_agent_runs().unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].run, new.run);
    assert!(registry.take_agent_slot(new.run.id, 6).unwrap());
    assert_eq!(registry.agent_update_holds(None).unwrap().len(), 1);
}

/// One caller that starts agents without end can take every slot, but not
/// each one that frees: the person goes first, however much of theirs is under
/// way, and then whoever has the least.
#[test]
fn a_free_slot_goes_to_the_person_and_then_to_the_least_busy_caller() {
    let (mut registry, _directory, request) = fixture();
    let busy = capacity_child_origin(&mut registry);
    let other = Origin::Browser;
    registry.use_concurrency(concurrency::Setting::fixed(2));
    let mut submit = |origin: &Origin, key: &str| {
        waiting_agent(&mut registry, origin, &request, key)
            .unwrap()
            .run
            .id
    };
    for key in ["holds-1", "holds-2"] {
        submit(&busy, key);
    }
    let agents = ["third", "fourth"].map(|key| submit(&busy, key));
    let others = submit(&other, "other");
    let person = ["1", "2", "3", "4", "5"].map(|key| submit(&Origin::User, key));
    let waiting: Vec<_> = registry
        .queued_agent_runs()
        .unwrap()
        .into_iter()
        .map(|queued| queued.run)
        .filter(|run| run.result.diagnostic.is_some())
        .map(|run| run.id)
        .collect();
    assert_eq!(waiting, [&person[..], &[others], &agents].concat());
}

/// A later release can save an agent, a run or a run's state that this one has
/// no word for. What it can't read stays queued, with what the same agent has
/// behind it, and hides no other agent.
#[test]
fn what_cannot_be_read_keeps_its_queue_and_hides_no_other_agent() {
    let (mut registry, _directory, request) = fixture();
    let [readable, agent, run, state] = ["readable", "agent", "run", "state"].map(|key| {
        let request = Submit {
            idempotency_key: key.into(),
            ..request.clone()
        };
        registry.submit_agent(&Origin::User, &request, 1).unwrap()
    });
    let held = [&agent, &run, &state].map(|first| {
        let next = follow_up(first.agent.id, &format!("behind {}", first.run.id));
        let next = registry.submit_agent(&Origin::User, &next, 2).unwrap();
        (first.run.id, next.run.id)
    });
    for (change, id) in [
        (
            "UPDATE agents SET record = json_set(record, '$.spec.provider', 'Later') WHERE id = ?1",
            agent.agent.id.to_string(),
        ),
        (
            "UPDATE agent_runs SET record = json_set(record, '$.state', 'Later') WHERE id = ?1",
            run.run.id.to_string(),
        ),
        (
            "UPDATE agent_runs SET state = 'later', record = json_set(record, '$.state', 'Later')
             WHERE id = ?1",
            state.run.id.to_string(),
        ),
    ] {
        assert_eq!(registry.db.execute(change, [id]).unwrap(), 1);
    }

    let listed: Vec<_> = registry
        .agents(None)
        .unwrap()
        .into_iter()
        .map(|agent| agent.id)
        .collect();
    assert_eq!(listed, [state.agent.id, run.agent.id, readable.agent.id]);
    let queued: Vec<_> = registry
        .queued_agent_runs()
        .unwrap()
        .into_iter()
        .map(|queued| queued.run.id)
        .collect();
    assert_eq!(queued, [readable.run.id]);
    for (first, behind) in held {
        assert_eq!(registry.run_ahead_of(behind).unwrap(), Some(first));
        assert!(registry.agent_run_is_queued(behind).unwrap());
    }
}

/// Work in a state only a later release has a word for counts as under way until
/// it is over, so that nobody closes its chat without being asked.
#[test]
fn a_run_in_an_unknown_state_is_under_way_until_it_is_over() {
    let (mut registry, _directory, request) = fixture();
    let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let (agent, run) = (accepted.agent.id, accepted.run.id);
    for (finished, told) in [("null", Some((run, State::Running))), ("5", None)] {
        let change = format!(
            "UPDATE agent_runs SET state = 'later',
                 record = json_set(record, '$.state', 'Later', '$.finished_ms', {finished})
             WHERE id = ?1"
        );
        let changed = registry.db.execute(&change, [run.to_string()]).unwrap();
        assert_eq!(changed, 1);
        assert_eq!(registry.latest_agent_run_state(agent).unwrap(), told);
        assert_eq!(registry.standing_agent_run_state(agent).unwrap(), told);
    }
}

/// What an agent was sent and this version can't read doesn't keep its process
/// from being told of as gone. The run is left for the release that reads it.
#[test]
fn a_process_ends_with_a_run_that_cannot_be_read() {
    let (mut registry, _directory, request) = fixture();
    let (accepted, source) = agent_in_a_turn(&mut registry, &request);
    let behind = follow_up(accepted.agent.id, "behind");
    let behind = registry.submit_agent(&Origin::User, &behind, 3).unwrap();
    let change = "UPDATE agent_runs SET record = json_set(record, '$.state', 'Later')
                  WHERE id = ?1";
    let run = accepted.run.id.to_string();
    assert_eq!(registry.db.execute(change, [&run]).unwrap(), 1);
    registry.settle_lost_agent_runs(&source, 4).unwrap();
    assert!(registry.stop_agent_process(&source, 5).unwrap());
    assert!(registry.agent_process_ended(accepted.agent.id).unwrap());
    let state: String = registry
        .db
        .query_row(
            "SELECT state FROM agent_runs WHERE id = ?1",
            [&run],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "running");
    assert!(registry.agent_run_is_queued(behind.run.id).unwrap());
    assert_eq!(
        registry.run_ahead_of(behind.run.id).unwrap(),
        Some(accepted.run.id)
    );
}

/// Where an agent runs is recognised by what this version knows of it. A later
/// release may have saved more, and another run of the daemon is still another
/// place.
#[test]
fn a_place_a_later_release_saved_is_given_up_like_any_other() {
    let (mut registry, _directory, request) = fixture();
    let (accepted, source) = agent_in_a_turn(&mut registry, &request);
    let agent = accepted.agent.id;
    registry
        .db
        .execute(
            "INSERT OR REPLACE INTO agent_launches(agent, session_id, source) VALUES (?1, ?2, ?3)",
            params![
                agent.to_string(),
                source.id().to_string(),
                encode(&source).unwrap()
            ],
        )
        .unwrap();
    for table in ["agent_launches", "agent_authorities"] {
        let changed = registry
            .db
            .execute(
                &format!("UPDATE {table} SET source = json_set(source, '$.Chat.later', 1)"),
                [],
            )
            .unwrap();
        assert_eq!(changed, 1);
    }
    let kept = |registry: &Registry| {
        ["agent_launches", "agent_authorities"].map(|table| {
            registry
                .db
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap()
        })
    };

    let mut elsewhere = source.clone();
    if let HostedSession::Chat(chat) = &mut elsewhere {
        chat.proof.as_mut().unwrap().host_incarnation =
            crate::model::HostIncarnation::new("another");
    }
    registry
        .clear_quiescent_agent_launch(agent, &elsewhere)
        .unwrap();
    registry.retire_agent_authority(&elsewhere).unwrap();
    assert_eq!(kept(&registry), [1, 1]);

    registry
        .clear_quiescent_agent_launch(agent, &source)
        .unwrap();
    registry.retire_agent_authority(&source).unwrap();
    assert_eq!(kept(&registry), [0, 0]);
}

#[test]
fn an_agent_holds_at_most_max_queued_prompts_behind_its_run() {
    use crate::agent_execution::mailbox::State as Mail;
    let (mut registry, _directory, request) = fixture();
    let (first, source) = agent_in_a_turn(&mut registry, &request);
    for index in 0..MAX_QUEUED {
        let queued = registry
            .submit_agent(
                &Origin::User,
                &follow_up(first.agent.id, &format!("q{index}")),
                3,
            )
            .unwrap();
        assert!(registry.agent_run_is_queued(queued.run.id).unwrap());
    }
    let before = registry.model().unwrap();
    let refusal = registry
        .submit_agent(&Origin::User, &follow_up(first.agent.id, "one-too-many"), 4)
        .unwrap_err();
    assert!(refusal.to_string().starts_with(QUEUE_FULL), "{refusal}");
    assert!(
        refusal.to_string().contains(&MAX_QUEUED.to_string()),
        "{refusal}"
    );
    assert_eq!(registry.model().unwrap(), before);

    // A message waits for room rather than being refused.
    let message = pending_message(&mut registry, &source, "Later", 5);
    assert!(matches!(
        hand_message(&mut registry, &first.agent, &source, &message, 6),
        MessageHandoff::QueueFull
    ));
    assert_eq!(message_state(&registry, &message), Mail::Pending);
}

pub(super) fn message_state(
    registry: &Registry,
    message: &crate::agent_execution::mailbox::Message,
) -> crate::agent_execution::mailbox::State {
    registry.message(message.id).unwrap().unwrap().state
}

#[test]
fn a_message_run_that_ends_unsent_gives_its_message_back() {
    use crate::agent_execution::mailbox::State as Mail;
    for (end, cut_short) in [
        (ProcessEnd::Stopped, true),
        (ProcessEnd::Stopped, false),
        (ProcessEnd::Closed, true),
    ] {
        let (mut registry, _directory, request) = fixture();
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        let source = source();
        registry
            .bind_agent(accepted.agent.id, None, source.clone())
            .unwrap();
        registry.register_agent_authority(&source).unwrap();
        let first = registry
            .update_agent_run(
                accepted.run.id,
                accepted.run.revision,
                Update::Started {
                    provider_key: "turn".into(),
                },
                2,
            )
            .unwrap();
        if !cut_short {
            registry
                .update_agent_run(
                    first.id,
                    first.revision,
                    Update::Finished {
                        state: State::Succeeded,
                        result: Default::default(),
                    },
                    3,
                )
                .unwrap();
        }
        // Behind a running turn the message waits as an unsent run; with
        // none ahead, nothing has claimed it yet either.
        let (message, queued) = message_run(&mut registry, &accepted.agent, &source, 4);
        assert!(registry.agent_run_is_queued(queued.run.id).unwrap());
        assert_eq!(message_state(&registry, &message), Mail::Delivered);

        assert!(registry.end_agent_process(&source, 5, end, None).unwrap());
        let run = registry.agent_run(queued.run.id).unwrap();
        if end == ProcessEnd::Stopped && !cut_short {
            // Nothing was cut short, so it waits for the resumed process.
            assert_eq!(run.state, State::Accepted);
            assert_eq!(message_state(&registry, &message), Mail::Delivered);
            continue;
        }
        assert_eq!(run.state, State::Cancelled, "{end:?}");
        if end == ProcessEnd::Stopped {
            assert_eq!(
                run.result.diagnostic.as_deref(),
                Some(STOPPED_BEHIND_MESSAGE)
            );
        }
        assert_eq!(
            message_state(&registry, &message),
            Mail::Pending,
            "{end:?}: a message whose run never reached the provider waits again"
        );
    }
}

#[test]
fn a_message_run_the_provider_started_keeps_its_message_given() {
    use crate::agent_execution::mailbox::State as Mail;
    let (mut registry, _directory, request) = fixture();
    let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let source = source();
    registry
        .bind_agent(accepted.agent.id, None, source.clone())
        .unwrap();
    let first = registry
        .update_agent_run(
            accepted.run.id,
            accepted.run.revision,
            Update::Started {
                provider_key: "turn".into(),
            },
            2,
        )
        .unwrap();
    registry
        .update_agent_run(
            first.id,
            first.revision,
            Update::Finished {
                state: State::Succeeded,
                result: Default::default(),
            },
            3,
        )
        .unwrap();
    let (message, run) = message_run(&mut registry, &accepted.agent, &source, 4);
    let started = registry
        .update_agent_run(
            run.run.id,
            run.run.revision,
            Update::Started {
                provider_key: "message-turn".into(),
            },
            5,
        )
        .unwrap();
    registry
        .update_agent_run(
            started.id,
            started.revision,
            Update::Finished {
                state: State::Failed,
                result: Default::default(),
            },
            6,
        )
        .unwrap();
    assert_eq!(
        message_state(&registry, &message),
        Mail::Delivered,
        "the provider had the prompt, so giving the message again would repeat it"
    );

    // A run that fails before its provider starts it gives the message
    // back, as a failed reopening does.
    let (message, run) = message_run(&mut registry, &accepted.agent, &source, 7);
    registry
        .update_agent_run(
            run.run.id,
            run.run.revision,
            Update::Finished {
                state: State::Failed,
                result: Default::default(),
            },
            8,
        )
        .unwrap();
    assert_eq!(message_state(&registry, &message), Mail::Pending);
}

#[test]
fn a_claimed_message_run_ended_by_a_stop_or_close_keeps_its_message_given() {
    use crate::agent_execution::mailbox::State as Mail;
    for end in [ProcessEnd::Stopped, ProcessEnd::Closed] {
        for close in [false, true] {
            if close && end == ProcessEnd::Stopped {
                continue;
            }
            let (mut registry, _directory, request) = fixture();
            let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
            let source = source();
            registry
                .bind_agent(accepted.agent.id, None, source.clone())
                .unwrap();
            registry.register_agent_authority(&source).unwrap();
            let first = registry
                .update_agent_run(
                    accepted.run.id,
                    accepted.run.revision,
                    Update::Started {
                        provider_key: "turn".into(),
                    },
                    2,
                )
                .unwrap();
            registry
                .update_agent_run(
                    first.id,
                    first.revision,
                    Update::Finished {
                        state: State::Succeeded,
                        result: Default::default(),
                    },
                    3,
                )
                .unwrap();
            // Its dispatcher claimed it and wrote the prompt; the
            // provider has not acknowledged the turn yet.
            let (message, run) = message_run(&mut registry, &accepted.agent, &source, 4);
            assert!(registry.claim_agent_dispatch(&run, 5).unwrap());
            assert!(!registry.agent_run_is_queued(run.run.id).unwrap());

            if close {
                let current = registry.agent_run(run.run.id).unwrap();
                registry.cancel_agent_run_at_close(&current, 6).unwrap();
            } else {
                assert!(registry.end_agent_process(&source, 6, end, None).unwrap());
            }
            assert_eq!(
                registry.agent_run(run.run.id).unwrap().state,
                State::Cancelled
            );
            assert_eq!(
                message_state(&registry, &message),
                Mail::Delivered,
                "{end:?} close={close}: the provider may have the prompt, so giving the message again could repeat it"
            );
        }
    }
}

/// A daemon stop ends the exact provider's authority and turn but keeps
/// the agent, its pane and its channel, so the conversation resumes in
/// place; an explicit Close of the same state still retires all three.
#[test]
fn daemon_stop_keeps_the_agent_pane_and_channel_that_close_retires() {
    use crate::workspace_model::views::Scope;
    for end in [ProcessEnd::Stopped, ProcessEnd::Closed] {
        let (mut registry, directory, request) = fixture();
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        let source = source();
        registry
            .bind_agent(accepted.agent.id, None, source.clone())
            .unwrap();
        registry.register_agent_authority(&source).unwrap();
        let started = registry
            .update_agent_run(
                accepted.run.id,
                accepted.run.revision,
                Update::Started {
                    provider_key: "turn".into(),
                },
                2,
            )
            .unwrap();
        assert_eq!(started.state, State::Running);
        let HostedSession::Chat(chat) = &source else {
            unreachable!()
        };
        let channel = accepted.agent.channel().unwrap();
        let scope = Scope::Channel(channel);
        let pane = crate::workspace_model::views::Pane {
            id: crate::model::CardId::from_uuid(accepted.agent.id.as_uuid()),
            title: "Mid-turn agent".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            kind: crate::model::CardKind::Chat(chat.clone()),
            scope: None,
        };
        registry
            .apply(&ModelEdit::SeedView {
                scope: scope.clone(),
                panes: vec![pane.clone()],
                closed: vec![],
            })
            .unwrap();

        assert!(registry.end_agent_process(&source, 5, end, None).unwrap());

        let agent = registry.agent(accepted.agent.id).unwrap();
        let view = super::super::views::read(&registry.db, &scope).unwrap();
        let run = registry.agent_run(accepted.run.id).unwrap();
        // Either way the old descriptor can never act again, and the
        // interrupted prompt is finished rather than left for a resend.
        assert!(registry.retained_agent_authority(chat.id).is_err());
        assert_eq!(run.state, State::Cancelled);
        if end == ProcessEnd::Closed {
            assert!(agent.closed);
            assert!(view.panes.is_empty());
            assert!(view.retired.contains(&pane.id));
            continue;
        }
        assert!(!agent.closed, "a daemon stop must not close the agent");
        assert_eq!(agent.session.as_ref(), Some(&source));
        assert_eq!(view.panes, vec![pane.clone()], "the pane stays in place");
        assert!(view.retired.is_empty());
        assert!(registry.model().unwrap().channel(channel).is_some());
        assert!(
            run.result
                .diagnostic
                .as_deref()
                .is_some_and(|text| text.contains("process stopped before this prompt finished")),
            "{run:?}"
        );

        // Startup repeats the stop for every same-boot retirement receipt
        // and interrupts unproven runs; neither may close or re-announce.
        drop(registry);
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        let sequence = registry.execution_sequence().unwrap();
        assert!(!registry.stop_agent_process(&source, 6).unwrap());
        registry.interrupt_unproven_agent_runs(7).unwrap();
        assert_eq!(registry.execution_sequence().unwrap(), sequence);
        assert!(!registry.agent(accepted.agent.id).unwrap().closed);
        assert_eq!(
            super::super::views::read(&registry.db, &scope)
                .unwrap()
                .panes,
            vec![pane.clone()]
        );
        assert_eq!(registry.agent_run(accepted.run.id).unwrap(), run);
        // The stop recorded that the process ended: closing needs no
        // teardown proof from it.
        assert!(registry.agent_process_ended(accepted.agent.id).unwrap());
        // Lookups by session still find it, so its card can close it.
        assert_eq!(
            registry.agent_for_session(chat.id).unwrap().map(|a| a.id),
            Some(accepted.agent.id)
        );
        assert_eq!(
            registry.active_agent_directories().unwrap(),
            vec![directory.path().to_owned()],
            "its directory stays protected for the resume"
        );
        assert!(registry.cleanup_execution_is_quiescent().unwrap());
        // Moving the stopped card keeps the stop record.
        let moved = other_channel(&mut registry, directory.path());
        registry
            .apply(&ModelEdit::ChangeView {
                scope: scope.clone(),
                expected_revision: registry.view_revision(&scope).unwrap(),
                operation: uuid::Uuid::new_v4(),
                change: crate::workspace_model::views::Change::Transfer {
                    id: pane.id,
                    destination: moved.clone(),
                    before: None,
                },
            })
            .unwrap();
        assert_eq!(registry.agent(accepted.agent.id).unwrap().placement, moved);
        assert!(registry.agent_process_ended(accepted.agent.id).unwrap());
        let scope = moved;

        // The resumed conversation's process takes over the same agent
        // and pane, now that the stop proved its predecessor ended.
        let mut successor = chat.clone();
        successor.id = crate::model::TerminalId::new();
        if let Some(proof) = &mut successor.proof {
            proof.host_incarnation = crate::model::HostIncarnation::new("new");
        }
        let mut other = registry;
        assert!(other.adopt_successor(chat, &successor, None).unwrap());
        let agent = other.agent(accepted.agent.id).unwrap();
        assert_eq!(agent.session, Some(HostedSession::Chat(successor.clone())));
        assert_eq!(
            other.agent_for_session(successor.id).unwrap().map(|a| a.id),
            Some(accepted.agent.id)
        );
        assert!(other.agent_for_session(chat.id).unwrap().is_none());
        assert!(!other.agent_process_ended(accepted.agent.id).unwrap());
        let view = super::super::views::read(&other.db, &scope).unwrap();
        assert_eq!(view.panes.len(), 1);
        assert_eq!(view.panes[0].id, pane.id);
        assert_eq!(
            view.panes[0].kind,
            crate::model::CardKind::Chat(successor.clone())
        );
        assert!(
            !other.adopt_successor(chat, &successor, None).unwrap(),
            "a second adoption finds no agent on the predecessor"
        );
        // The adopted agent takes new work.
        let follow_up = Submit {
            destination: Destination::Existing(accepted.agent.id),
            idempotency_key: "after-restart".into(),
            ..request.clone()
        };
        other.submit_agent(&Origin::User, &follow_up, 8).unwrap();
    }
}

#[test]
fn a_successor_cannot_adopt_a_predecessor_that_still_holds_authority() {
    let (mut registry, _directory, request) = fixture();
    let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let source = source();
    registry
        .bind_agent(accepted.agent.id, None, source.clone())
        .unwrap();
    registry.register_agent_authority(&source).unwrap();
    let HostedSession::Chat(chat) = &source else {
        unreachable!()
    };
    let mut successor = chat.clone();
    successor.id = crate::model::TerminalId::new();
    assert!(
        registry
            .adopt_successor(chat, &successor, None)
            .unwrap_err()
            .contains("may still be running")
    );
    let mut provider = successor.clone();
    provider.launch.provider = Provider::Codex;
    assert!(registry.adopt_successor(chat, &provider, None).is_err());
    assert!(registry.adopt_successor(chat, chat, None).is_err());
    // A run left unsettled (no stop recorded it) also refuses.
    registry.stop_agent_process(&source, 2).unwrap();
    let follow_up = Submit {
        destination: Destination::Existing(accepted.agent.id),
        idempotency_key: "unsettled".into(),
        ..request
    };
    let follow_up = registry.submit_agent(&Origin::User, &follow_up, 3).unwrap();
    // Claimed, so it may have been sent to the stopped process.
    assert!(registry.claim_agent_dispatch(&follow_up, 3).unwrap());
    assert!(
        registry
            .adopt_successor(chat, &successor, None)
            .unwrap_err()
            .contains("unsettled work")
    );
    assert_eq!(
        registry.agent(accepted.agent.id).unwrap().session,
        Some(source.clone())
    );
    // Closing the stopped process's card still retires the agent, though
    // its row no longer names the process.
    assert!(registry.retire_agent_process(&source, 4).unwrap());
    assert!(registry.agent(accepted.agent.id).unwrap().closed);
    assert!(!registry.agent_process_ended(accepted.agent.id).unwrap());
}

/// The stop marker lives only in the stored JSON. A build without it, and
/// the IPC `Agent`, must read such a record unchanged.
#[test]
fn a_stop_marker_is_invisible_to_the_agent_shape_older_builds_decode() {
    let (mut registry, _directory, request) = fixture();
    let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let stopped = source();
    registry
        .bind_agent(accepted.agent.id, None, stopped.clone())
        .unwrap();
    registry.stop_agent_process(&stopped, 2).unwrap();
    let record: String = registry
        .db
        .query_row(
            "SELECT record FROM agents WHERE id = ?1",
            [accepted.agent.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let raw: serde_json::Value = serde_json::from_str(&record).unwrap();
    assert_eq!(raw["process_end"], stopped.id().to_string());
    // `Agent` is the shape every older build decodes; it gains no field.
    let decoded: Agent = decode(&record).unwrap();
    assert_eq!(decoded, registry.agent(accepted.agent.id).unwrap());
    assert!(!encode(&decoded).unwrap().contains("process_end"));
}

#[test]
fn a_successor_bound_to_another_agent_is_refused_readably() {
    let (mut registry, _directory, request) = fixture();
    let first = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let stopped = source();
    registry
        .bind_agent(first.agent.id, None, stopped.clone())
        .unwrap();
    let HostedSession::Chat(chat) = &stopped else {
        unreachable!()
    };
    registry.stop_agent_process(&stopped, 3).unwrap();
    let second = registry
        .submit_agent(
            &Origin::User,
            &Submit {
                idempotency_key: "second".into(),
                ..request
            },
            4,
        )
        .unwrap();
    let other = source();
    registry
        .bind_agent(second.agent.id, None, other.clone())
        .unwrap();
    let HostedSession::Chat(taken) = &other else {
        unreachable!()
    };
    let mut successor = taken.clone();
    successor.launch = chat.launch.clone();
    assert!(
        registry
            .adopt_successor(chat, &successor, None)
            .unwrap_err()
            .contains("another agent")
    );
    assert!(registry.agent_process_ended(first.agent.id).unwrap());
}

#[test]
fn ended_console_provenance_survives_batched_and_late_hints_move_and_restart() {
    use crate::workspace_model::views::{Change, Scope};
    for process_retirement in [false, true] {
        let (mut registry, directory, accepted, pane) = console_pane_fixture();
        let scope = Scope::Channel(accepted.agent.channel().unwrap());
        registry
            .apply(&ModelEdit::SeedView {
                scope: scope.clone(),
                panes: vec![pane.clone()],
                closed: vec![],
            })
            .unwrap();
        let target = other_channel(&mut registry, directory.path());
        registry
            .apply(&ModelEdit::ChangeView {
                scope: scope.clone(),
                expected_revision: registry.view_revision(&scope).unwrap(),
                operation: uuid::Uuid::new_v4(),
                change: Change::Transfer {
                    id: pane.id,
                    destination: target.clone(),
                    before: None,
                },
            })
            .unwrap();
        let mut ended = ended_console(&pane);
        let crate::model::CardKind::Terminal(session) = &mut ended.kind else {
            unreachable!()
        };
        session.resume_hint = Some("batched final provider session hint".into());
        session.transcript_path = Some(directory.path().join("console.log"));
        publish_console(&mut registry, &target, &pane, &ended).unwrap();
        let mut late = ended.clone();
        let crate::model::CardKind::Terminal(session) = &mut late.kind else {
            unreachable!()
        };
        session.resume_hint = Some("late final provider session hint".into());
        late.title = "Completed console".into();
        publish_console(&mut registry, &target, &ended, &late).unwrap();
        let run = registry.agent_run(accepted.run.id).unwrap();
        drop(registry);
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        if process_retirement {
            let source = registry.agent(accepted.agent.id).unwrap().session.unwrap();
            assert!(registry.retire_agent_process(&source, 5).unwrap());
        } else {
            registry
                .close_agent(&Origin::User, accepted.agent.id)
                .unwrap();
        }
        let view = super::super::views::read(&registry.db, &target).unwrap();
        assert!(view.panes.is_empty());
        assert!(view.retired.contains(&pane.id));
        assert!(registry.agent(accepted.agent.id).unwrap().closed);
        assert_eq!(registry.agent_run(accepted.run.id).unwrap(), run);
        let marker_count: u64 = registry
            .db
            .query_row(
                "SELECT count(*) FROM shared_view_terminal_sources",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            marker_count, 0,
            "pane removal cascades exact generation annotation"
        );
        registry
            .close_agent(&Origin::User, accepted.agent.id)
            .unwrap();
    }
}

#[test]
fn repeated_closed_agent_repairs_proven_console_but_refuses_unproven_historical_end() {
    use crate::workspace_model::views::Scope;
    for proven in [false, true] {
        let (mut registry, _directory, accepted, pane) = console_pane_fixture();
        registry
            .close_agent(&Origin::User, accepted.agent.id)
            .unwrap();
        let scope = Scope::Channel(accepted.agent.channel().unwrap());
        let ended = ended_console(&pane);
        registry
            .apply(&ModelEdit::SeedView {
                scope: scope.clone(),
                panes: vec![if proven { pane.clone() } else { ended.clone() }],
                closed: vec![],
            })
            .unwrap();
        if proven {
            publish_console(&mut registry, &scope, &pane, &ended).unwrap();
        }
        if !proven {
            // Upgrade an older store containing only the already-ended
            // descriptor. Migration must not invent historical proof.
            let legacy =
                super::super::automation_proposals::published_fixture_from_rows(&registry, 12);
            drop(registry);
            registry = Registry::at(&legacy).unwrap();
        }
        let before = registry.model().unwrap();
        let run = registry.agent_run(accepted.run.id).unwrap();
        let result = registry.close_agent(&Origin::User, accepted.agent.id);
        if proven {
            result.unwrap();
            assert!(
                super::super::views::read(&registry.db, &scope)
                    .unwrap()
                    .panes
                    .is_empty()
            );
        } else {
            assert!(
                result
                    .unwrap_err()
                    .contains("historical generation proof is unavailable")
            );
            assert_eq!(
                registry.model().unwrap(),
                before,
                "missing proof cannot report successful retirement or alter durable state"
            );
            assert_eq!(
                super::super::views::read(&registry.db, &scope)
                    .unwrap()
                    .panes,
                vec![ended]
            );
        }
        assert_eq!(registry.agent_run(accepted.run.id).unwrap(), run);
    }
}

#[test]
fn ended_console_successors_survive_old_close_and_stale_updates_are_refused() {
    use crate::workspace_model::views::Scope;
    for stale_before in [false, true] {
        let (mut registry, _directory, accepted, pane) = console_pane_fixture();
        let scope = Scope::Channel(accepted.agent.channel().unwrap());
        registry
            .apply(&ModelEdit::SeedView {
                scope: scope.clone(),
                panes: vec![pane.clone()],
                closed: vec![],
            })
            .unwrap();
        let ended = ended_console(&pane);
        publish_console(&mut registry, &scope, &pane, &ended).unwrap();
        let mut successor = pane.clone();
        let crate::model::CardKind::Terminal(session) = &mut successor.kind else {
            unreachable!()
        };
        let crate::model::TerminalContinuity::Live {
            host_incarnation, ..
        } = &mut session.continuity
        else {
            unreachable!()
        };
        *host_incarnation = crate::model::HostIncarnation::new("successor-generation");
        publish_console(&mut registry, &scope, &ended, &successor).unwrap();
        let successor_end = ended_console(&successor);
        let before = registry.model().unwrap();
        let updated = publish_console(
            &mut registry,
            &scope,
            if stale_before { &pane } else { &successor },
            &successor_end,
        );
        let retained = if stale_before {
            assert!(
                updated
                    .unwrap_err()
                    .contains(Registry::VIEW_SOURCE_CONFLICT)
            );
            assert_eq!(registry.model().unwrap(), before);
            successor
        } else {
            updated.unwrap();
            successor_end
        };
        // The old agent can close, but neither a proved successor nor a
        // refused stale update grants ownership of the successor's pane.
        assert!(
            registry
                .close_agent(&Origin::User, accepted.agent.id)
                .unwrap()
                .closed
        );
        assert_eq!(
            super::super::views::read(&registry.db, &scope)
                .unwrap()
                .panes,
            vec![retained]
        );
    }
}

#[test]
fn ended_console_annotation_and_presentation_roll_back_in_one_transaction() {
    use crate::workspace_model::views::Scope;
    let (mut registry, _directory, accepted, pane) = console_pane_fixture();
    let scope = Scope::Channel(accepted.agent.channel().unwrap());
    registry
        .apply(&ModelEdit::SeedView {
            scope: scope.clone(),
            panes: vec![pane.clone()],
            closed: vec![],
        })
        .unwrap();
    let before = registry.model().unwrap();
    registry.db.execute_batch("CREATE TRIGGER reject_ended_view BEFORE UPDATE ON view_scopes BEGIN SELECT RAISE(FAIL,'fixture ended view failure'); END;").unwrap();
    assert!(publish_console(&mut registry, &scope, &pane, &ended_console(&pane)).is_err());
    assert_eq!(registry.model().unwrap(), before);
    let count: u64 = registry
        .db
        .query_row(
            "SELECT count(*) FROM shared_view_terminal_sources",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        count, 0,
        "failed view publication cannot leave a provenance marker"
    );
}

#[test]
fn close_retires_only_its_current_shared_pane_and_keeps_report_durably() {
    use crate::workspace_model::views::{Change, Scope};
    let (mut registry, directory, accepted, pane) = closed_pane_fixture();
    let source = Scope::Channel(accepted.agent.channel().unwrap());
    let target = other_channel(&mut registry, directory.path());
    let mut other = pane.clone();
    other.id = crate::model::CardId::new();
    let crate::model::CardKind::Chat(session) = &mut other.kind else {
        unreachable!()
    };
    session.id = crate::model::TerminalId::new();
    for (scope, panes) in [
        (source.clone(), vec![pane.clone()]),
        (target.clone(), vec![other.clone()]),
    ] {
        registry
            .apply(&ModelEdit::SeedView {
                scope,
                panes,
                closed: vec![],
            })
            .unwrap();
    }
    registry
        .apply(&ModelEdit::ChangeView {
            scope: source.clone(),
            expected_revision: registry.view_revision(&source).unwrap(),
            operation: uuid::Uuid::new_v4(),
            change: Change::Transfer {
                id: pane.id,
                destination: target.clone(),
                before: None,
            },
        })
        .unwrap();
    let run = registry.agent_run(accepted.run.id).unwrap();
    registry
        .close_agent(&Origin::User, accepted.agent.id)
        .unwrap();
    let view = super::super::views::read(&registry.db, &target).unwrap();
    assert_eq!(view.panes, vec![other]);
    assert!(view.retired.contains(&pane.id));
    assert!(registry.agent(accepted.agent.id).unwrap().closed);
    assert_eq!(registry.agent_run(accepted.run.id).unwrap(), run);
    let sequence = registry.execution_sequence().unwrap();
    registry
        .close_agent(&Origin::User, accepted.agent.id)
        .unwrap();
    assert_eq!(registry.execution_sequence().unwrap(), sequence);
    // An old window cannot republish the retired descriptor on reconnect.
    registry
        .apply(&ModelEdit::SeedView {
            scope: target.clone(),
            panes: vec![pane],
            closed: vec![],
        })
        .unwrap();
    drop(registry);
    let registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    assert_eq!(
        super::super::views::read(&registry.db, &target).unwrap(),
        view
    );
    assert_eq!(registry.agent_run(accepted.run.id).unwrap(), run);
}

#[test]
fn repeated_close_repairs_old_stale_panes_but_keeps_replacement_resources() {
    use crate::workspace_model::views::Scope;
    let (mut registry, _directory, accepted, pane) = closed_pane_fixture();
    let scope = Scope::Channel(accepted.agent.channel().unwrap());
    // Simulate the older close implementation, which left no pane tombstone.
    registry
        .close_agent(&Origin::User, accepted.agent.id)
        .unwrap();
    registry
        .apply(&ModelEdit::SeedView {
            scope: scope.clone(),
            panes: vec![pane.clone()],
            closed: vec![],
        })
        .unwrap();
    assert!(
        registry
            .close_agent(
                &Origin::Child {
                    parent: Lineage(crate::model::TerminalId::new())
                },
                accepted.agent.id
            )
            .is_err()
    );
    registry
        .close_agent(&Origin::User, accepted.agent.id)
        .unwrap();
    assert!(
        super::super::views::read(&registry.db, &scope)
            .unwrap()
            .panes
            .is_empty()
    );

    for replacement in 0..3 {
        let (mut registry, _directory, accepted, mut pane) = closed_pane_fixture();
        let scope = Scope::Channel(accepted.agent.channel().unwrap());
        let crate::model::CardKind::Chat(session) = &mut pane.kind else {
            unreachable!()
        };
        match replacement {
            0 => session.id = crate::model::TerminalId::new(),
            1 => {
                session.proof.as_mut().unwrap().host_incarnation =
                    crate::model::HostIncarnation::new("successor")
            }
            2 => session
                .launch
                .recipe
                .arguments
                .push("--different-owner".into()),
            _ => unreachable!(),
        }
        registry
            .apply(&ModelEdit::SeedView {
                scope: scope.clone(),
                panes: vec![pane.clone()],
                closed: vec![],
            })
            .unwrap();
        registry
            .close_agent(&Origin::User, accepted.agent.id)
            .unwrap();
        assert_eq!(
            super::super::views::read(&registry.db, &scope)
                .unwrap()
                .panes,
            vec![pane]
        );
    }
}

#[test]
fn pane_retirement_and_agent_close_roll_back_together() {
    use crate::workspace_model::views::Scope;
    let (mut registry, _directory, accepted, pane) = closed_pane_fixture();
    let scope = Scope::Channel(accepted.agent.channel().unwrap());
    registry
        .apply(&ModelEdit::SeedView {
            scope,
            panes: vec![pane],
            closed: vec![],
        })
        .unwrap();
    let before = registry.model().unwrap();
    registry.db.execute_batch("CREATE TRIGGER reject_agent_close BEFORE UPDATE OF closed ON agents BEGIN SELECT RAISE(FAIL, 'fixture close failure'); END;").unwrap();
    assert!(
        registry
            .close_agent(&Origin::User, accepted.agent.id)
            .is_err()
    );
    assert_eq!(registry.model().unwrap(), before);
}

#[test]
fn process_retirement_and_automation_attention_commit_or_roll_back_together() {
    let (mut registry, _directory, request) = fixture();
    let Destination::New(spec) = request.destination else {
        unreachable!()
    };
    let definition = serde_json::from_value(serde_json::json!({
        "name":"Fixture", "prompt":"Fixture prompt", "agent":spec,
        "schedule":{"pattern":{"daily":{"hour":9,"minute":0}},"timezone":"UTC"},
        "session_mode":"fresh","precheck":null
    }))
    .unwrap();
    let automation = registry
        .create_automation(
            definition,
            100,
            crate::automations::DirectoryIdentity {
                device: 1,
                inode: 1,
            },
        )
        .unwrap();
    let accepted = registry
        .claim_automation(
            automation.id,
            1,
            None,
            crate::automations::Trigger::Manual {
                request: uuid::Uuid::new_v4(),
            },
            None,
            true,
            None,
            200,
        )
        .unwrap()
        .accepted
        .unwrap();
    let retained = source();
    registry
        .bind_agent(accepted.agent.id, None, retained.clone())
        .unwrap();
    let started = registry
        .update_agent_run(
            accepted.run.id,
            accepted.run.revision,
            Update::Started {
                provider_key: "fixture".into(),
            },
            300,
        )
        .unwrap();
    let waiting = registry
        .update_agent_run(started.id, started.revision, Update::Waiting, 400)
        .unwrap();
    let original = registry
        .pending_automation_attention(100)
        .unwrap()
        .remove(0);
    registry
        .db
        .execute_batch(
            "CREATE TEMP TRIGGER fail_attention BEFORE INSERT ON automation_run_attention
            BEGIN SELECT RAISE(ABORT, 'fixture attention staging failure'); END;",
        )
        .unwrap();
    assert!(registry.retire_agent_process(&retained, 500).is_err());
    assert_eq!(registry.agent_run(waiting.id).unwrap(), waiting);
    assert!(!registry.agent(accepted.agent.id).unwrap().closed);
    let pending = registry.pending_automation_attention(100).unwrap();
    assert_eq!(pending[0].receipt, original.receipt);
    assert_eq!(
        pending[0].event, original.event,
        "failed replacement retains the previous edge"
    );
    registry
        .db
        .execute_batch("DROP TRIGGER fail_attention")
        .unwrap();
    assert!(registry.retire_agent_process(&retained, 500).unwrap());
    assert!(registry.agent(accepted.agent.id).unwrap().closed);
    let cancelled = registry.agent_run(waiting.id).unwrap();
    assert_eq!(cancelled.state, State::Cancelled);
    let pending = registry.pending_automation_attention(100).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].receipt.run, waiting.id);
    assert_eq!(pending[0].receipt.revision, cancelled.revision);
    assert_eq!(
        pending[0].event.evidence.kind,
        crate::notifications::Kind::Cancelled
    );
    assert_eq!(pending[0].event.source_session, Some(retained.id()));
    assert!(!registry.ack_automation_attention(original.receipt).unwrap());
}

#[test]
fn process_retirement_commits_closed_agent_and_moved_pane_together() {
    use crate::workspace_model::views::{Change, Scope};
    for reject_close in [false, true] {
        let (mut registry, directory, accepted, pane) = closed_pane_fixture();
        let initial = Scope::Channel(accepted.agent.channel().unwrap());
        let moved = other_channel(&mut registry, directory.path());
        registry
            .apply(&ModelEdit::SeedView {
                scope: initial.clone(),
                panes: vec![pane.clone()],
                closed: vec![],
            })
            .unwrap();
        registry
            .apply(&ModelEdit::ChangeView {
                scope: initial.clone(),
                expected_revision: registry.view_revision(&initial).unwrap(),
                operation: uuid::Uuid::new_v4(),
                change: Change::Transfer {
                    id: pane.id,
                    destination: moved.clone(),
                    before: None,
                },
            })
            .unwrap();
        let before = registry.model().unwrap();
        let run = registry.agent_run(accepted.run.id).unwrap();
        let retained = registry.agent(accepted.agent.id).unwrap().session.unwrap();
        if reject_close {
            registry.db.execute_batch("CREATE TRIGGER reject_process_retirement BEFORE UPDATE OF closed ON agents BEGIN SELECT RAISE(FAIL, 'fixture close failure'); END;").unwrap();
            assert!(registry.retire_agent_process(&retained, 4).is_err());
            assert_eq!(registry.model().unwrap(), before);
        } else {
            assert!(registry.retire_agent_process(&retained, 4).unwrap());
            let view = super::super::views::read(&registry.db, &moved).unwrap();
            assert!(view.panes.is_empty());
            assert!(view.retired.contains(&pane.id));
            assert!(registry.agent(accepted.agent.id).unwrap().closed);
            assert_eq!(registry.agent_run(accepted.run.id).unwrap(), run);
            drop(registry);
            let registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
            assert_eq!(
                super::super::views::read(&registry.db, &moved).unwrap(),
                view
            );
            assert!(registry.agent(accepted.agent.id).unwrap().closed);
            assert_eq!(registry.agent_run(accepted.run.id).unwrap(), run);
        }
    }
}

#[test]
fn an_agent_is_found_by_its_conversation_before_and_after_it_started() {
    let (mut registry, _directory, request) = fixture();
    let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    registry.claim_agent_dispatch(&accepted, 2).unwrap();
    let session = source();
    let found = |registry: &Registry| {
        registry
            .agent_of_session(session.id())
            .unwrap()
            .map(|agent| agent.id)
    };
    assert_eq!(found(&registry), None);
    registry
        .reserve_agent_launch(accepted.agent.id, &session)
        .unwrap();
    assert_eq!(found(&registry), Some(accepted.agent.id));
    registry
        .bind_agent(accepted.agent.id, None, session.clone())
        .unwrap();
    assert_eq!(found(&registry), Some(accepted.agent.id));

    // Resumed, the conversation starts in a session its agent isn't in yet.
    let HostedSession::Chat(chat) = &session else {
        unreachable!()
    };
    let successor = TerminalId::new();
    registry
        .prepare_chat_successor(successor, chat, None, |_| false)
        .unwrap();
    assert_eq!(
        registry
            .agent_of_session(successor)
            .unwrap()
            .map(|agent| agent.id),
        Some(accepted.agent.id)
    );
}

/// Reopened from the provider's own history, a conversation has a session
/// that nothing links to the agent it was started for.
#[test]
fn an_open_agent_another_started_is_found_by_its_providers_conversation() {
    use crate::model::{CardId, CardKind, TerminalContinuity, TerminalSession};

    enum Kept {
        Chat,
        /// A terminal started to resume it.
        Command,
        /// A terminal seen in it after it started.
        Pane,
    }
    let child = Origin::Child {
        parent: Lineage(TerminalId::new()),
    };
    for (origin, kept) in [
        (child.clone(), Kept::Chat),
        (child.clone(), Kept::Command),
        (child.clone(), Kept::Pane),
        (Origin::User, Kept::Chat),
        (Origin::User, Kept::Command),
        (Origin::User, Kept::Pane),
    ] {
        let found = origin == child;
        let (mut registry, _directory, request) = fixture();
        let accepted = registry.submit_agent(&origin, &request, 1).unwrap();
        registry.claim_agent_dispatch(&accepted, 2).unwrap();
        let HostedSession::Chat(chat) = source() else {
            unreachable!()
        };
        let conversation = chat.launch.session_id.clone().unwrap();
        let mut terminal = TerminalSession {
            id: chat.id,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            launch: chat.launch.recipe.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::Live {
                host_session_id: chat.proof.as_ref().unwrap().host_session_id.clone(),
                boot_id: chat.proof.as_ref().unwrap().boot_id.clone(),
                host_incarnation: chat.proof.as_ref().unwrap().host_incarnation.clone(),
            },
        };
        let resume = vec!["--resume".into(), conversation.clone()];
        terminal.launch.arguments = match kept {
            Kept::Command => resume,
            _ => Vec::new(),
        };
        let session = match kept {
            Kept::Chat => HostedSession::Chat(chat),
            _ => HostedSession::Terminal(terminal.clone()),
        };
        registry
            .reserve_agent_launch(accepted.agent.id, &session)
            .unwrap();
        registry
            .bind_agent(accepted.agent.id, None, session)
            .unwrap();
        if matches!(kept, Kept::Pane) {
            assert_eq!(
                registry.open_agent_started_with(&conversation).unwrap(),
                None
            );
            terminal.resume_hint = Some(format!("claude --resume {conversation}"));
            registry
                .apply(&ModelEdit::SeedView {
                    scope: accepted.agent.placement.clone(),
                    panes: vec![crate::workspace_model::views::Pane {
                        id: CardId::from_uuid(accepted.agent.id.as_uuid()),
                        title: "Review".into(),
                        user_title: None,
                        agent_title: None,
                        pending_terminal_start: false,
                        width_fraction: 0.5,
                        kind: CardKind::Terminal(terminal),
                        scope: None,
                    }],
                    closed: vec![],
                })
                .unwrap();
        }
        assert_eq!(registry.agent_of_session(TerminalId::new()).unwrap(), None);
        assert_eq!(
            registry
                .open_agent_started_with(&conversation.to_uppercase())
                .unwrap()
                .map(|agent| agent.id),
            found.then_some(accepted.agent.id)
        );
        assert_eq!(registry.open_agent_started_with("another").unwrap(), None);
        assert_eq!(registry.open_agent_started_with("").unwrap(), None);
        let had_it = |registry: &Registry| {
            registry
                .open_or_closed_agent_started_with(&conversation)
                .unwrap()
                .map(|agent| agent.id)
        };
        assert_eq!(had_it(&registry), found.then_some(accepted.agent.id));
        // Once it is closed the conversation is no open agent's.
        if matches!(kept, Kept::Chat | Kept::Command) {
            let run = registry.agent_run(accepted.run.id).unwrap();
            registry.cancel_agent_run_at_close(&run, 3).unwrap();
            registry.close_agent(&origin, accepted.agent.id).unwrap();
            assert_eq!(
                registry.open_agent_started_with(&conversation).unwrap(),
                None
            );
            assert_eq!(had_it(&registry), found.then_some(accepted.agent.id));
        }
    }
}

#[test]
fn automatic_cleanup_waits_for_accepted_dispatch_and_bound_ownership_retirement() {
    let (mut registry, _directory, request) = fixture();
    assert!(registry.cleanup_execution_is_quiescent().unwrap());
    let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    assert!(!registry.cleanup_execution_is_quiescent().unwrap());
    registry.claim_agent_dispatch(&accepted, 2).unwrap();
    let session = source();
    registry
        .reserve_agent_launch(accepted.agent.id, &session)
        .unwrap();
    assert!(!registry.cleanup_execution_is_quiescent().unwrap());
    registry
        .bind_agent(accepted.agent.id, None, session)
        .unwrap();
    let started = registry
        .update_agent_run(
            accepted.run.id,
            accepted.run.revision,
            Update::Started {
                provider_key: "confirmed".into(),
            },
            3,
        )
        .unwrap();
    registry
        .update_agent_run(
            accepted.run.id,
            started.revision,
            Update::Finished {
                state: State::Succeeded,
                result: Default::default(),
            },
            4,
        )
        .unwrap();
    // A completed turn is not proof that its provider process has ended.
    assert!(!registry.cleanup_execution_is_quiescent().unwrap());
    registry
        .close_agent(&Origin::User, accepted.agent.id)
        .unwrap();
    assert!(registry.cleanup_execution_is_quiescent().unwrap());
}

#[test]
fn update_holds_include_accepted_dispatch_and_unbound_provider_work() {
    let (mut registry, _directory, mut request) = fixture();
    let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let session = source();
    let assert_held = |registry: &Registry, by: Option<crate::model::TerminalId>| {
        let holds = registry.agent_update_holds(None).unwrap();
        assert_eq!(holds.len(), 1);
        assert!(holds[0].blocker.contains(&accepted.agent.id.to_string()));
        assert_eq!(holds[0].session, by);
    };
    assert_held(&registry, None);
    registry.claim_agent_dispatch(&accepted, 2).unwrap();
    assert_held(&registry, None);
    registry
        .reserve_agent_launch(accepted.agent.id, &session)
        .unwrap();
    // A launch still being confirmed is not yet any session's work.
    assert_held(&registry, None);
    registry
        .bind_agent(accepted.agent.id, None, session.clone())
        .unwrap();
    // Bound, its accepted run is the work its own session delivers next.
    assert_held(&registry, Some(session.id()));
    registry
        .update_agent_run(
            accepted.run.id,
            accepted.run.revision,
            Update::Started {
                provider_key: "confirmed".into(),
            },
            3,
        )
        .unwrap();
    assert!(registry.agent_update_holds(None).unwrap().is_empty());

    // A message queued unsent behind the running turn is durable and
    // follows the agent to the successor daemon, so it holds nothing.
    let follow_up = Submit {
        name: None,
        destination: Destination::Existing(accepted.agent.id),
        prompt: "and then this".into(),
        idempotency_key: "queued-follow-up".into(),
    };
    let queued = registry.submit_agent(&Origin::User, &follow_up, 4).unwrap();
    assert_eq!(queued.run.state, State::Accepted);
    assert!(registry.agent_run_is_queued(queued.run.id).unwrap());
    assert!(registry.agent_update_holds(None).unwrap().is_empty());
    // Once a dispatcher claims it, its delivery is in flight and is
    // never redispatched after a restart: the session waits for it.
    assert!(registry.claim_agent_dispatch(&queued, 5).unwrap());
    assert_held(&registry, Some(session.id()));
    // A dispatcher that finds the provider busy returns it to the queue.
    assert!(registry.release_agent_dispatch(queued.run.id).unwrap());
    assert!(registry.agent_update_holds(None).unwrap().is_empty());

    request.idempotency_key = "unbound-provider".into();
    let unbound = registry.submit_agent(&Origin::User, &request, 6).unwrap();
    registry
        .update_agent_run(
            unbound.run.id,
            unbound.run.revision,
            Update::Started {
                provider_key: "unbound".into(),
            },
            7,
        )
        .unwrap();
    let holds = registry.agent_update_holds(None).unwrap();
    let unbound_hold = holds
        .iter()
        .find(|hold| hold.blocker.contains(&unbound.agent.id.to_string()))
        .unwrap();
    assert_eq!(holds.len(), 1);
    assert_eq!(unbound_hold.session, None);
}

#[test]
fn an_unsent_queue_proves_update_readiness_only_after_a_confirmed_outcome() {
    for ending in [State::Cancelled, State::Interrupted] {
        let (mut registry, _directory, request) = fixture();
        let first = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        let session = source();
        registry
            .bind_agent(first.agent.id, None, session.clone())
            .unwrap();
        let started = registry
            .update_agent_run(
                first.run.id,
                first.run.revision,
                Update::Started {
                    provider_key: "confirmed".into(),
                },
                2,
            )
            .unwrap();
        let followup = Submit {
            name: None,
            destination: Destination::Existing(first.agent.id),
            prompt: "Still waiting to be sent".into(),
            idempotency_key: "queued-for-update".into(),
        };
        let queued = registry.submit_agent(&Origin::User, &followup, 3).unwrap();
        assert!(registry.agent_queues_ready_for_update().unwrap().is_empty());
        registry
            .update_agent_run(
                first.run.id,
                started.revision,
                Update::Finished {
                    state: ending,
                    result: Default::default(),
                },
                4,
            )
            .unwrap();
        assert_eq!(
            registry.latest_agent_run(first.agent.id).unwrap(),
            queued.run
        );
        let ready = registry.agent_queues_ready_for_update().unwrap();
        if ending == State::Cancelled {
            assert_eq!(ready, BTreeSet::from([session.id()]));
            assert!(registry.claim_agent_dispatch(&queued, 5).unwrap());
            assert!(registry.agent_queues_ready_for_update().unwrap().is_empty());
        } else {
            assert!(ready.is_empty());
            // Its owner has looked at what it did and sent more work.
            let continued = registry
                .submit_agent_with_spec(
                    &Origin::User,
                    &Submit {
                        idempotency_key: "after-looking".into(),
                        ..followup
                    },
                    Selection::default(),
                    Some(first.run.id),
                    5,
                )
                .unwrap();
            assert_eq!(continued.run.state, State::Accepted);
            assert_eq!(
                registry.agent_queues_ready_for_update().unwrap(),
                BTreeSet::from([session.id()])
            );
        }
    }
}

#[test]
fn every_recorded_run_transition_advances_the_model_sequence() {
    let (mut registry, _directory, request) = fixture();
    let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let mut sequence = registry.execution_sequence().unwrap();
    let mut revision = accepted.run.revision;
    for update in [
        Update::Started {
            provider_key: "provider".into(),
        },
        Update::Waiting,
        Update::Resumed,
        Update::Finished {
            state: State::Succeeded,
            result: Default::default(),
        },
    ] {
        revision = registry
            .update_agent_run(accepted.run.id, revision, update, 2)
            .unwrap()
            .revision;
        let next = registry.execution_sequence().unwrap();
        assert_eq!(next, sequence + 1, "each transition is one model edge");
        sequence = next;
    }
    // A rejected (stale or settled) update records nothing and so must not
    // produce an edge that watchers would mistake for a transition.
    assert!(
        registry
            .update_agent_run(accepted.run.id, revision, Update::Waiting, 3)
            .is_err()
    );
    assert_eq!(registry.execution_sequence().unwrap(), sequence);
}

#[test]
fn resident_release_retires_only_its_own_completed_writer_capability() {
    let (mut registry, _directory, _) = fixture();
    let source = source();
    let token = registry.register_agent_authority(&source).unwrap();
    assert!(
        registry
            .inspect_resident_release(&source, ResidentRelease::ReadOnlyHistory)
            .is_err()
    );
    registry
        .inspect_resident_release(&source, ResidentRelease::CompletedWriter)
        .unwrap();
    assert!(
        registry.execution_origin(&token).is_ok(),
        "inspection cannot revoke a capability"
    );
    let mut confirmed = source.clone();
    let HostedSession::Chat(session) = &mut confirmed else {
        unreachable!()
    };
    session.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    registry
        .retire_resident_release(&confirmed, ResidentRelease::CompletedWriter)
        .unwrap();
    assert!(registry.execution_origin(&token).is_err());
    assert!(
        registry
            .retained_agent_authority_source(source.id())
            .unwrap()
            .is_none()
    );
}

#[test]
fn resident_release_preserves_successor_capability() {
    let (mut registry, _directory, _) = fixture();
    let source = source();
    let mut successor = source.clone();
    let HostedSession::Chat(session) = &mut successor else {
        unreachable!()
    };
    session.proof.as_mut().unwrap().host_incarnation =
        crate::model::HostIncarnation::new("successor");
    let token = registry.fresh_agent_authority(&successor).unwrap();
    assert!(
        registry
            .retire_resident_release(&source, ResidentRelease::CompletedWriter)
            .is_err()
    );
    assert!(registry.execution_origin(&token).is_ok());
    assert_eq!(
        registry
            .retained_agent_authority_source(source.id())
            .unwrap(),
        Some(successor)
    );
}

#[test]
fn resident_release_preserves_managed_pending_and_delegated_work() {
    for (delegated, bound) in [(false, false), (false, true), (true, false)] {
        let (mut registry, _directory, request) = fixture();
        let source = source();
        let token = registry.register_agent_authority(&source).unwrap();
        let origin = if delegated {
            registry.execution_origin(&token).unwrap()
        } else {
            Origin::User
        };
        let accepted = registry.submit_agent(&origin, &request, 1).unwrap();
        if !delegated {
            registry
                .reserve_agent_launch(accepted.agent.id, &source)
                .unwrap();
            if bound {
                registry
                    .bind_agent(accepted.agent.id, None, source.clone())
                    .unwrap();
            }
        }
        assert!(
            registry
                .retire_resident_release(&source, ResidentRelease::CompletedWriter)
                .is_err()
        );
        assert!(registry.execution_origin(&token).is_ok());
        assert_eq!(
            registry.latest_agent_run(accepted.agent.id).unwrap().state,
            State::Accepted
        );
    }
}

#[test]
fn authority_retirement_and_proved_successor_are_exact_source_fenced() {
    let (mut registry, _directory, _) = fixture();
    let source = source();
    let authority = registry.register_agent_authority(&source).unwrap();
    let mut successor = source.clone();
    let HostedSession::Chat(next) = &mut successor else {
        unreachable!()
    };
    next.proof.as_mut().unwrap().host_incarnation = crate::model::HostIncarnation::new("next");
    assert!(registry.register_agent_authority(&successor).is_err());
    let mut unrelated = successor.clone();
    let HostedSession::Chat(other) = &mut unrelated else {
        unreachable!()
    };
    other.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    assert!(registry.adopt_agent_authority(&source, &unrelated).is_err());
    assert!(registry.adopt_agent_authority(&source, &successor).unwrap());
    assert!(!registry.adopt_agent_authority(&source, &successor).unwrap());
    assert_eq!(
        registry.register_agent_authority(&successor).unwrap(),
        authority
    );
    registry.retire_agent_authority(&source).unwrap();
    assert_eq!(
        registry.checked_agent_authority_source(&authority).unwrap(),
        Some(successor.clone())
    );
    registry.retire_agent_authority(&successor).unwrap();
    assert!(registry.execution_origin(&authority).is_err());
    assert!(registry.checked_agent_authority_source(&authority).is_err());
}

#[test]
fn authenticated_adoption_keeps_pending_launch_private_and_advances_bound_identity_atomically() {
    let (mut registry, _directory, request) = fixture();
    let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let source = source();
    registry
        .reserve_agent_launch(accepted.agent.id, &source)
        .unwrap();
    let token = registry.register_agent_authority(&source).unwrap();
    let mut next = source.clone();
    let HostedSession::Chat(session) = &mut next else {
        unreachable!()
    };
    session.proof.as_mut().unwrap().host_incarnation = crate::model::HostIncarnation::new("next");
    assert!(
        !registry
            .adopt_authenticated_agent_session(std::slice::from_ref(&source), &next)
            .unwrap()
    );
    assert!(
        registry.agent(accepted.agent.id).unwrap().session.is_none(),
        "pending launch is never published by adoption"
    );
    assert_eq!(
        registry.pending_agent_launch(accepted.agent.id).unwrap(),
        Some(next.clone())
    );
    assert_eq!(
        registry.checked_agent_authority_source(&token).unwrap(),
        Some(next.clone())
    );
    registry
        .bind_agent(accepted.agent.id, None, next.clone())
        .unwrap();
    let mut final_source = next.clone();
    let HostedSession::Chat(session) = &mut final_source else {
        unreachable!()
    };
    session.proof.as_mut().unwrap().host_incarnation = crate::model::HostIncarnation::new("final");
    registry.db.execute_batch("CREATE TRIGGER reject_adoption BEFORE UPDATE ON agents BEGIN SELECT RAISE(ABORT, 'fixture failed ownership commit'); END;").unwrap();
    assert!(
        registry
            .adopt_authenticated_agent_session(std::slice::from_ref(&next), &final_source)
            .is_err()
    );
    assert_eq!(
        registry.agent(accepted.agent.id).unwrap().session,
        Some(next.clone())
    );
    assert_eq!(
        registry.checked_agent_authority_source(&token).unwrap(),
        Some(next.clone())
    );
    registry
        .db
        .execute_batch("DROP TRIGGER reject_adoption;")
        .unwrap();
    assert!(
        registry
            .adopt_authenticated_agent_session(std::slice::from_ref(&source), &final_source)
            .is_err(),
        "a stale unrelated source cannot rotate current authority"
    );
    assert!(
        registry
            .adopt_authenticated_agent_session(std::slice::from_ref(&next), &final_source)
            .unwrap()
    );
    assert_eq!(
        registry.agent(accepted.agent.id).unwrap().session,
        Some(final_source.clone())
    );
    assert_eq!(
        registry.checked_agent_authority_source(&token).unwrap(),
        Some(final_source)
    );
    assert_eq!(
        registry.agent_run(accepted.run.id).unwrap(),
        accepted.run,
        "adoption never resends or settles the accepted prompt"
    );
}

#[test]
fn codex_identity_update_requires_the_owned_threads_first_id() {
    let codex = owned_codex();
    let thread = uuid::Uuid::new_v4().to_string();
    let learned = |source: &crate::chat::Session| {
        let mut next = source.clone();
        next.launch.session_id = Some(thread.clone());
        next
    };
    assert!(confirmed_identity_update(&codex, &learned(&codex)));
    let mut durable = learned(&codex);
    durable.native_continuity = crate::chat::NativeContinuity::Durable {
        provider_version: "0.157.1".into(),
    };
    assert!(confirmed_identity_update(&codex, &durable));
    let mut invalid_continuity = durable.clone();
    invalid_continuity.native_continuity = crate::chat::NativeContinuity::Durable {
        provider_version: String::new(),
    };
    assert!(!confirmed_identity_update(&codex, &invalid_continuity));
    invalid_continuity.native_continuity =
        crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
    assert!(!confirmed_identity_update(&codex, &invalid_continuity));
    // A begun thread never changes its ID.
    let mut begun = codex.clone();
    begun.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    assert!(!confirmed_identity_update(&begun, &learned(&begun)));
    // Anything else changing is not identity learning.
    let mut changed = learned(&codex);
    changed.launch.recipe.arguments.push("--model".into());
    assert!(!confirmed_identity_update(&codex, &changed));
    let mut reproved = learned(&codex);
    reproved.proof = None;
    assert!(!confirmed_identity_update(&codex, &reproved));
    // A shared or external server's thread is not this conversation's.
    let mut shared = codex.clone();
    shared.owned_codex_listener = None;
    assert!(!confirmed_identity_update(&shared, &learned(&shared)));
    let mut unproved = codex.clone();
    unproved.proof = None;
    assert!(!confirmed_identity_update(&unproved, &learned(&unproved)));
    let mut invalid = codex.clone();
    invalid.launch.session_id = Some("not-a-thread".into());
    assert!(!confirmed_identity_update(&codex, &invalid));
    // Plain Claude sessions do not learn this way.
    let HostedSession::Chat(mut claude) = source() else {
        unreachable!()
    };
    claude.launch.session_id = None;
    assert!(!confirmed_identity_update(&claude, &learned(&claude)));
}

#[test]
fn acp_identity_update_learns_first_id_from_the_same_actor() {
    for provider in [Provider::Antigravity, Provider::Muse] {
        let HostedSession::Chat(mut source) = source() else {
            unreachable!()
        };
        source.launch.provider = provider;
        source.launch.recipe.program = provider.executable().into();
        source.launch.session_id = None;
        let named = |id: &str| crate::chat::Session {
            launch: crate::chat::Launch {
                session_id: Some(id.into()),
                ..source.launch.clone()
            },
            ..source.clone()
        };
        let current = named("opaque-session-id");
        assert!(crate::chat::is_first_stable_identity_update(
            &source, &current
        ));
        assert!(!confirmed_identity_update(&current, &named("another-id")));
        for id in ["", "control\n", &"x".repeat(257)] {
            assert!(!confirmed_identity_update(&source, &named(id)));
        }
        let mut changed = current;
        changed.launch.recipe.working_directory = "/elsewhere".into();
        assert!(!confirmed_identity_update(&source, &changed));
        changed.launch.recipe = source.launch.recipe.clone();
        changed.proof = None;
        assert!(!confirmed_identity_update(&source, &changed));
    }
}

/// A daemon-hosted Codex thread on its own listener, before its provider
/// names the thread.
fn owned_codex() -> crate::chat::Session {
    let HostedSession::Chat(mut codex) = source() else {
        unreachable!()
    };
    codex.launch.provider = Provider::Codex;
    codex.launch.recipe.program = "codex".into();
    codex.launch.recipe.arguments = vec!["--remote".into(), "unix://".into()];
    codex.launch.session_id = None;
    let proof = codex.proof.clone().unwrap();
    assert!(codex.claim_owned_codex_listener(std::path::Path::new("/run/fixture"), &proof));
    codex
}

/// Where this daemon allocates [`owned_codex`]'s listener.
fn fixture_listeners() -> CodexListenerRoots {
    CodexListenerRoots::at("/run/fixture".into())
}

fn with_thread(source: &crate::chat::Session, thread: &str) -> crate::chat::Session {
    let mut named = source.clone();
    named.launch.session_id = Some(thread.into());
    named
}

/// #3095: an abandoned update's checkpoint was the only record of the
/// threads its Codex agents had begun, so their restored chats started
/// over and retired the agents.
#[test]
fn abandoned_checkpoint_identities_reach_only_chats_still_showing_their_process() {
    use crate::{
        model::{CardId, CardKind},
        upgrade::handoff,
        workspace_model::views::{Pane, Scope},
    };
    let (mut registry, _directory, mut request) = fixture();
    if let Destination::New(spec) = &mut request.destination {
        spec.provider = Provider::Codex;
    }
    let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let agent_chat = owned_codex();
    registry
        .bind_agent(
            accepted.agent.id,
            None,
            HostedSession::Chat(agent_chat.clone()),
        )
        .unwrap();
    // A chat pane no agent owns.
    let plain = owned_codex();
    // A pane since reset to a draft that would start a new conversation.
    let drafted = owned_codex();
    let mut draft = drafted.clone();
    draft.proof = None;
    // A pane that learned its ID from a window already.
    let known = owned_codex();
    // A chat no pane or agent shows any more.
    let closed = owned_codex();
    // An agent whose own pane was reset to a draft.
    request.idempotency_key = "second-request".into();
    let reset = registry.submit_agent(&Origin::User, &request, 2).unwrap();
    let reset_chat = owned_codex();
    registry
        .bind_agent(
            reset.agent.id,
            None,
            HostedSession::Chat(reset_chat.clone()),
        )
        .unwrap();
    let mut reset_draft = reset_chat.clone();
    reset_draft.proof = None;
    let thread = |_| uuid::Uuid::new_v4().to_string();
    let threads: Vec<String> = (0..6).map(thread).collect();
    let pane = |id: CardId, chat: &crate::chat::Session| Pane {
        id,
        title: "Codex".into(),
        user_title: None,
        agent_title: None,
        width_fraction: 0.25,
        pending_terminal_start: false,
        kind: CardKind::Chat(chat.clone()),
        scope: None,
    };
    let agent_pane = CardId::from_uuid(accepted.agent.id.as_uuid());
    registry
        .apply(&ModelEdit::SeedView {
            scope: Scope::Channel(accepted.agent.channel().unwrap()),
            panes: vec![
                pane(agent_pane, &agent_chat),
                pane(CardId::new(), &plain),
                pane(CardId::new(), &draft),
                pane(CardId::new(), &with_thread(&known, &threads[3])),
            ],
            closed: vec![],
        })
        .unwrap();
    registry
        .apply(&ModelEdit::SeedView {
            scope: Scope::Channel(reset.agent.channel().unwrap()),
            panes: vec![pane(
                CardId::from_uuid(reset.agent.id.as_uuid()),
                &reset_draft,
            )],
            closed: vec![],
        })
        .unwrap();
    let checkpoint: Vec<_> = [&agent_chat, &plain, &drafted, &known, &closed, &reset_chat]
        .into_iter()
        .zip(&threads)
        .map(|(source, thread)| handoff::Chat {
            source: source.clone(),
            previous_sources: Vec::new(),
            launch: with_thread(source, thread).launch,
        })
        .collect();

    let saved = registry.save_checkpoint_identities(&checkpoint, &fixture_listeners());
    assert_eq!(
        saved,
        IdentityWriteback {
            written: vec![agent_chat.id, plain.id],
            unrecoverable: vec![drafted.id, reset_chat.id],
            failed: Vec::new(),
        }
    );
    let learned = with_thread(&agent_chat, &threads[0]);
    assert_eq!(
        registry.agent(accepted.agent.id).unwrap().session,
        Some(HostedSession::Chat(learned.clone()))
    );
    let shown = |id| super::super::views::chat_pane_session(&registry.db, id).unwrap();
    assert_eq!(shown(agent_chat.id), Some(learned));
    assert_eq!(shown(plain.id), Some(with_thread(&plain, &threads[1])));
    assert_eq!(shown(drafted.id), Some(draft));
    assert_eq!(shown(known.id), Some(with_thread(&known, &threads[3])));
    // Its agent is left as unnamed as the pane that reopens it.
    assert_eq!(
        registry.agent(reset.agent.id).unwrap().session,
        Some(HostedSession::Chat(reset_chat.clone()))
    );
    assert_eq!(shown(reset_chat.id), Some(reset_draft));
    // Every later start reads the same archive and changes nothing.
    assert_eq!(
        registry.save_checkpoint_identities(&checkpoint, &fixture_listeners()),
        IdentityWriteback {
            written: Vec::new(),
            unrecoverable: vec![drafted.id, reset_chat.id],
            failed: Vec::new(),
        }
    );
}

/// A hint only an abandoned update recorded reaches the pane still showing that
/// terminal's process, and never replaces what the pane learned since.
#[test]
fn checkpoint_hints_reach_only_panes_still_showing_their_process() {
    use crate::{
        model::{CardId, CardKind, TerminalContinuity, TerminalSession},
        workspace_model::views::{Pane, Scope},
    };
    let (mut registry, _directory, request) = fixture();
    let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let issued_by = |name: &str| TerminalContinuity::DetachedSameBoot {
        host_session_id: crate::model::HostSessionId::new(name),
        boot_id: crate::model::BootId::new("earlier-boot"),
        host_incarnation: crate::model::HostIncarnation::new(name),
    };
    let terminal = |hint: Option<&str>| TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: crate::model::LaunchRecipe::shell("/work".into()).unwrap(),
        transcript_path: None,
        resume_hint: hint.map(str::to_owned),
        continuity: issued_by("source"),
    };
    let recorded = |shown: &TerminalSession| TerminalSession {
        resume_hint: Some("recorded".into()),
        ..shown.clone()
    };
    let unlearned = terminal(None);
    let older = terminal(None);
    let learned = terminal(Some("learned"));
    let mut replaced = terminal(None);
    let replaced_source = recorded(&replaced);
    replaced.continuity = issued_by("later");
    let closed = terminal(None);
    // The update before this one issued what the pane still shows.
    let mut carried_again = recorded(&older);
    carried_again.continuity = issued_by("later");
    registry
        .apply(&ModelEdit::SeedView {
            scope: Scope::Channel(accepted.agent.channel().unwrap()),
            panes: [&unlearned, &older, &learned, &replaced]
                .into_iter()
                .map(|session| Pane {
                    id: CardId::new(),
                    title: "Terminal".into(),
                    user_title: None,
                    agent_title: None,
                    width_fraction: 0.25,
                    pending_terminal_start: false,
                    kind: CardKind::Terminal(session.clone()),
                    scope: None,
                })
                .collect(),
            closed: vec![],
        })
        .unwrap();
    let hint = |registry: &Registry, id: TerminalId| {
        registry
            .model()
            .unwrap()
            .views
            .into_iter()
            .flat_map(|view| view.panes)
            .find_map(|pane| match pane.kind {
                CardKind::Terminal(session) if session.id == id => Some(session.resume_hint),
                _ => None,
            })
            .unwrap()
    };

    let unlearned_source = recorded(&unlearned);
    let learned_source = recorded(&learned);
    let none: &[TerminalSession] = &[];
    for (source, previous, ended, changed) in [
        (&unlearned_source, none, false, true),
        (&unlearned_source, none, false, false),
        (&carried_again, std::slice::from_ref(&older), false, true),
        (&learned_source, none, false, false),
        (&replaced_source, none, true, false),
        (&recorded(&closed), none, true, false),
    ] {
        assert_eq!(
            registry.save_checkpoint_hint(source, previous, ended),
            Ok(changed)
        );
    }
    assert_eq!(hint(&registry, unlearned.id).as_deref(), Some("recorded"));
    assert_eq!(hint(&registry, older.id).as_deref(), Some("recorded"));
    assert_eq!(hint(&registry, learned.id).as_deref(), Some("learned"));
    assert_eq!(hint(&registry, replaced.id), None);

    // The hint read as the daemon stopped for an update is the later one, if
    // nothing has run since.
    assert_eq!(
        registry.save_checkpoint_hint(&learned_source, none, true),
        Ok(true)
    );
    assert_eq!(hint(&registry, learned.id).as_deref(), Some("recorded"));
}

/// A Codex agent bound to an owned listener before its provider names the
/// thread: the agent, its descriptor without and with the thread, its
/// pane's ID and its channel.
struct UnnamedCodexAgent {
    agent: AgentId,
    unnamed: crate::chat::Session,
    named: crate::chat::Session,
    pane: crate::model::CardId,
    scope: crate::workspace_model::views::Scope,
}

fn unnamed_codex_agent(
    registry: &mut Registry,
    request: &mut Submit,
    key: &str,
) -> UnnamedCodexAgent {
    bound_codex_agent(registry, request, key, owned_codex())
}

fn bound_codex_agent(
    registry: &mut Registry,
    request: &mut Submit,
    key: &str,
    unnamed: crate::chat::Session,
) -> UnnamedCodexAgent {
    if let Destination::New(spec) = &mut request.destination {
        spec.provider = Provider::Codex;
    }
    request.idempotency_key = key.into();
    let accepted = registry.submit_agent(&Origin::User, request, 1).unwrap();
    registry
        .bind_agent(
            accepted.agent.id,
            None,
            HostedSession::Chat(unnamed.clone()),
        )
        .unwrap();
    let mut named = with_thread(&unnamed, &uuid::Uuid::new_v4().to_string());
    // What a verified Codex holder's confirmation saves with the ID.
    named.native_continuity = crate::chat::NativeContinuity::Durable {
        provider_version: "0.157.1".into(),
    };
    UnnamedCodexAgent {
        agent: accepted.agent.id,
        pane: crate::model::CardId::from_uuid(accepted.agent.id.as_uuid()),
        scope: crate::workspace_model::views::Scope::Channel(accepted.agent.channel().unwrap()),
        unnamed,
        named,
    }
}

/// Replaying an update issues its chats new capabilities before their agents
/// move on. Starts that then failed must not cost the chats the IDs that only
/// the checkpoint has, and a conversation started since must not get them.
#[test]
fn refused_starts_do_not_keep_a_chat_from_its_checkpoints_conversation() {
    use crate::upgrade::handoff;
    let (mut registry, _directory, mut request) = fixture();
    let issue = |registry: &mut Registry, chat: &crate::chat::Session| {
        let mut started = chat.clone();
        started.proof.as_mut().unwrap().host_incarnation =
            crate::model::HostIncarnation::new(uuid::Uuid::new_v4().to_string());
        let started = HostedSession::Chat(started);
        registry.fresh_agent_authority(&started).unwrap();
        started
    };
    let agents: Vec<_> = ["replayed", "elsewhere", "unnamed", "moved-on"]
        .into_iter()
        .map(|key| unnamed_codex_agent(&mut registry, &mut request, key))
        .collect();
    let thread = || uuid::Uuid::new_v4().to_string();
    let threads: Vec<_> = agents.iter().map(|_| thread()).collect();
    let mut shown: Vec<_> = agents.iter().map(|agent| agent.unnamed.clone()).collect();
    // This card has a conversation that its agent doesn't know of.
    shown[3] = with_thread(&shown[3], &thread());
    for (agent, chat) in agents.iter().zip(&shown) {
        registry
            .apply(&ModelEdit::SeedView {
                scope: agent.scope.clone(),
                panes: vec![chat_pane(agent.pane, chat)],
                closed: vec![],
            })
            .unwrap();
    }
    let mut issued = Vec::new();
    for _start in 0..3 {
        issued = agents
            .iter()
            .zip(&threads)
            .map(|(agent, thread)| issue(&mut registry, &with_thread(&agent.unnamed, thread)))
            .collect();
    }
    // Since then, one chat went on in another conversation, and one in a
    // conversation whose ID nothing recorded.
    issued[1] = issue(&mut registry, &with_thread(&agents[1].unnamed, &thread()));
    issued[2] = issue(&mut registry, &agents[2].unnamed);

    let checkpoint: Vec<_> = agents
        .iter()
        .zip(&threads)
        .map(|(agent, thread)| handoff::Chat {
            source: agent.unnamed.clone(),
            previous_sources: Vec::new(),
            launch: with_thread(&agent.unnamed, thread).launch,
        })
        .collect();
    let refused: Vec<_> = agents[1..].iter().map(|agent| agent.unnamed.id).collect();
    for written in [vec![agents[0].unnamed.id], Vec::new()] {
        assert_eq!(
            registry.save_checkpoint_identities(&checkpoint, &fixture_listeners()),
            IdentityWriteback {
                written,
                unrecoverable: refused.clone(),
                failed: Vec::new(),
            }
        );
        let learned = with_thread(&agents[0].unnamed, &threads[0]);
        assert_eq!(
            registry.agent(agents[0].agent).unwrap().session,
            Some(HostedSession::Chat(learned.clone()))
        );
        assert_eq!(
            saved_chat_pane(&registry, agents[0].pane),
            (learned, Some(threads[0].clone()))
        );
        for ((agent, shown), issued) in agents.iter().zip(&shown).zip(&issued).skip(1) {
            let bound = HostedSession::Chat(agent.unnamed.clone());
            assert_eq!(registry.agent(agent.agent).unwrap().session, Some(bound));
            assert_eq!(saved_chat_pane(&registry, agent.pane).0, *shown);
            let source = registry.retained_agent_authority_source(agent.unnamed.id);
            assert_eq!(source.unwrap().as_ref(), Some(issued));
        }
    }
}

/// A replay also rewrites a paired terminal's continuity and a legacy Codex
/// chat's listener. Only what it would have written for this very chat is its
/// own; every other capability stays, and the chat is reported.
#[test]
fn only_the_replays_own_terminal_and_listener_changes_return_a_chat() {
    use crate::{
        chat::Session,
        model::{HostIncarnation, HostSessionProof, TerminalContinuity, TerminalSession},
        upgrade::handoff,
    };
    let (mut registry, _directory, mut request) = fixture();
    let paired = || {
        let mut chat = owned_codex();
        let proof = chat.proof.clone().unwrap();
        chat.terminal = Some(Box::new(TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: chat.id,
            launch: chat.launch.recipe.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: hosted_by(&proof),
        }));
        chat
    };
    // As issued before a listener was recorded beside its recipe.
    let legacy_at = |root: &str| {
        let mut chat = owned_codex();
        chat.owned_codex_listener = None;
        chat.launch.recipe.arguments = vec![
            "--remote".into(),
            format!("unix://{root}/cagents-codex-{}/control.sock", chat.id),
        ];
        chat
    };
    let new_proof = |chat: &Session| HostSessionProof {
        host_incarnation: HostIncarnation::new(uuid::Uuid::new_v4().to_string()),
        ..chat.proof.clone().unwrap()
    };
    let relaunch = |chat: &Session| TerminalContinuity::RelaunchAvailable {
        recipe: chat.launch.terminal_recipe().unwrap(),
        last_exit: None,
    };
    let claim = |chat: &mut Session, root: &str, allocator: &HostSessionProof| {
        assert!(chat.claim_owned_codex_listener(std::path::Path::new(root), allocator));
    };
    // `started` arrives as the checkpoint's chat in the new daemon.
    type Start<'a> = &'a dyn Fn(&mut Session, &HostSessionProof);
    let thread = || uuid::Uuid::new_v4().to_string();
    let cases: [(&str, Session, bool, Start<'_>); 11] = [
        ("terminal to relaunch", paired(), true, &|started, _| {
            started.terminal.as_mut().unwrap().continuity = relaunch(started);
        }),
        (
            "terminal the new daemon runs",
            paired(),
            true,
            &|started, proof| {
                started.terminal.as_mut().unwrap().continuity = hosted_by(proof);
            },
        ),
        (
            "claimed listener",
            legacy_at("/run/fixture"),
            true,
            &|started, proof| {
                claim(started, "/run/fixture", proof);
            },
        ),
        ("another terminal", paired(), false, &|started, _| {
            let continuity = relaunch(started);
            let terminal = started.terminal.as_mut().unwrap();
            terminal.id = TerminalId::new();
            terminal.continuity = continuity;
        }),
        (
            "terminal of another daemon",
            paired(),
            false,
            &|started, _| {
                let another = new_proof(started);
                started.terminal.as_mut().unwrap().continuity = hosted_by(&another);
            },
        ),
        (
            "terminal of another conversation",
            paired(),
            false,
            &|started, _| {
                let continuity = relaunch(&with_thread(started, &thread()));
                started.terminal.as_mut().unwrap().continuity = continuity;
            },
        ),
        ("terminal left as it was", paired(), false, &|_, _| {}),
        (
            "listener never claimed",
            legacy_at("/run/fixture"),
            false,
            &|_, _| {},
        ),
        (
            "listener elsewhere",
            legacy_at("/run/elsewhere"),
            false,
            &|started, proof| {
                claim(started, "/run/elsewhere", proof);
            },
        ),
        (
            "listener of another daemon",
            legacy_at("/run/fixture"),
            false,
            &|started, _| {
                let another = new_proof(started);
                claim(started, "/run/fixture", &another);
            },
        ),
        (
            "conversation started since",
            paired(),
            false,
            &|started, _| {
                started.launch.session_id = Some(thread());
                started.terminal.as_mut().unwrap().continuity = relaunch(started);
            },
        ),
    ];

    let mut chats = Vec::new();
    for (name, source, returns, start) in cases {
        let agent = bound_codex_agent(&mut registry, &mut request, name, source);
        registry
            .apply(&ModelEdit::SeedView {
                scope: agent.scope.clone(),
                panes: vec![chat_pane(agent.pane, &agent.unnamed)],
                closed: vec![],
            })
            .unwrap();
        let learned = with_thread(&agent.unnamed, &thread());
        let mut started = learned.clone();
        let proof = new_proof(&agent.unnamed);
        started.proof = Some(proof.clone());
        start(&mut started, &proof);
        let started = HostedSession::Chat(started);
        registry.fresh_agent_authority(&started).unwrap();
        chats.push((name, returns, agent, learned, started));
    }
    let checkpoint: Vec<_> = chats
        .iter()
        .map(|(_, _, agent, learned, _)| handoff::Chat {
            source: agent.unnamed.clone(),
            previous_sources: Vec::new(),
            launch: learned.launch.clone(),
        })
        .collect();
    let ids = |returned: bool| -> Vec<_> {
        chats
            .iter()
            .filter(|(_, returns, ..)| *returns == returned)
            .map(|(_, _, agent, ..)| agent.unnamed.id)
            .collect()
    };
    for written in [ids(true), Vec::new()] {
        assert_eq!(
            registry.save_checkpoint_identities(&checkpoint, &fixture_listeners()),
            IdentityWriteback {
                written,
                unrecoverable: ids(false),
                failed: Vec::new(),
            }
        );
        for (name, returns, agent, learned, started) in &chats {
            let expected = if *returns { learned } else { &agent.unnamed };
            assert_eq!(
                registry.agent(agent.agent).unwrap().session,
                Some(HostedSession::Chat(expected.clone())),
                "{name}"
            );
            assert_eq!(
                saved_chat_pane(&registry, agent.pane).0,
                *expected,
                "{name}"
            );
            if !returns {
                let issued = registry.retained_agent_authority_source(agent.unnamed.id);
                assert_eq!(issued.unwrap().as_ref(), Some(started), "{name}");
            }
        }
    }
}

fn hosted_by(proof: &crate::model::HostSessionProof) -> crate::model::TerminalContinuity {
    crate::model::TerminalContinuity::DetachedSameBoot {
        host_session_id: proof.host_session_id.clone(),
        boot_id: proof.boot_id.clone(),
        host_incarnation: proof.host_incarnation.clone(),
    }
}

fn chat_pane(
    id: crate::model::CardId,
    chat: &crate::chat::Session,
) -> crate::workspace_model::views::Pane {
    crate::workspace_model::views::Pane {
        id,
        title: "Codex".into(),
        user_title: None,
        agent_title: None,
        width_fraction: 0.25,
        pending_terminal_start: false,
        kind: crate::model::CardKind::Chat(chat.clone()),
        scope: None,
    }
}

/// The pane's saved descriptor and its `provider_session` column.
fn saved_chat_pane(
    registry: &Registry,
    id: crate::model::CardId,
) -> (crate::chat::Session, Option<String>) {
    let (descriptor, provider_session): (String, Option<String>) = registry
        .db
        .query_row(
            "SELECT descriptor, provider_session FROM panes WHERE id = ?1",
            [id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let crate::model::CardKind::Chat(chat) = serde_json::from_str(&descriptor).unwrap() else {
        panic!("a chat pane");
    };
    (chat, provider_session)
}

/// Drops the thread ID from a pane's saved row, as a daemon before #3095's
/// fixes left the panes a window wrote from an agent it read too early.
fn forget_pane_thread(registry: &Registry, id: crate::model::CardId) {
    let (mut chat, _) = saved_chat_pane(registry, id);
    chat.launch.session_id = None;
    chat.native_continuity = crate::chat::NativeContinuity::ReconnectOnly;
    registry
        .db
        .execute(
            "UPDATE panes SET descriptor = ?2, provider_session = NULL WHERE id = ?1",
            params![
                id.to_string(),
                serde_json::to_string(&crate::model::CardKind::Chat(chat)).unwrap()
            ],
        )
        .unwrap();
}

/// #3095: the provider named a Codex agent's thread before its pane
/// existed, then a window wrote the pane from the agent it had read
/// before that. Recovery reads the pane once the process is gone.
#[test]
fn a_pane_written_without_its_agents_thread_id_takes_it_and_never_gives_it_up() {
    use crate::workspace_model::views::Change;
    let (mut registry, _directory, mut request) = fixture();
    let codex = unnamed_codex_agent(&mut registry, &mut request, "first-request");
    assert!(
        registry
            .adopt_authenticated_agent_session(
                &[HostedSession::Chat(codex.unnamed.clone())],
                &HostedSession::Chat(codex.named.clone()),
            )
            .unwrap()
    );
    assert!(
        super::super::views::chat_pane_session(&registry.db, codex.unnamed.id)
            .unwrap()
            .is_none()
    );
    registry
        .apply(&ModelEdit::SeedView {
            scope: codex.scope.clone(),
            panes: vec![chat_pane(codex.pane, &codex.unnamed)],
            closed: vec![],
        })
        .unwrap();
    let thread = codex.named.launch.session_id.clone();
    assert_eq!(
        saved_chat_pane(&registry, codex.pane),
        (codex.named.clone(), thread.clone())
    );

    // A window that saw the ID writes the pane without it, with a title.
    let current = |registry: &Registry| {
        registry
            .view_snapshot(&codex.scope)
            .unwrap()
            .0
            .unwrap()
            .panes
            .into_iter()
            .find(|pane| pane.id == codex.pane)
            .unwrap()
    };
    let before = current(&registry);
    let view = registry.view_snapshot(&codex.scope).unwrap().0.unwrap();
    let mut stale = chat_pane(codex.pane, &codex.unnamed);
    stale.title = "Renamed".into();
    registry
        .apply(&ModelEdit::ChangeView {
            scope: codex.scope.clone(),
            expected_revision: view.revision,
            operation: uuid::Uuid::new_v4(),
            change: Change::Update {
                before: before.clone(),
                pane: stale,
            },
        })
        .unwrap();
    assert_eq!(
        saved_chat_pane(&registry, codex.pane),
        (codex.named.clone(), thread.clone()),
        "the stale write keeps the ID"
    );
    assert_eq!(
        current(&registry).title,
        "Renamed",
        "the rest of the write applies"
    );

    // A write that only drops the ID changes nothing stored, but the new
    // revision sends the window back the pane it lacks.
    let before = current(&registry);
    let view = registry.view_snapshot(&codex.scope).unwrap().0.unwrap();
    let mut dropped = chat_pane(codex.pane, &codex.unnamed);
    dropped.title = before.title.clone();
    registry
        .apply(&ModelEdit::ChangeView {
            scope: codex.scope.clone(),
            expected_revision: view.revision,
            operation: uuid::Uuid::new_v4(),
            change: Change::Update {
                before: before.clone(),
                pane: dropped,
            },
        })
        .unwrap();
    let after = registry.view_snapshot(&codex.scope).unwrap().0.unwrap();
    assert!(after.revision > view.revision);
    assert_eq!(current(&registry), before);

    // Resetting the pane to a draft changes its proof, which is not
    // giving up an ID and stands.
    let before = current(&registry);
    let view = registry.view_snapshot(&codex.scope).unwrap().0.unwrap();
    let mut draft = codex.unnamed.clone();
    draft.proof = None;
    registry
        .apply(&ModelEdit::ChangeView {
            scope: codex.scope.clone(),
            expected_revision: view.revision,
            operation: uuid::Uuid::new_v4(),
            change: Change::Update {
                before: before.clone(),
                pane: crate::workspace_model::views::Pane {
                    kind: crate::model::CardKind::Chat(draft.clone()),
                    ..before
                },
            },
        })
        .unwrap();
    assert_eq!(saved_chat_pane(&registry, codex.pane), (draft, None));
}

/// The holder confirms a thread the agent already saved: its pane, written
/// without the ID, takes it then. A confirmation naming another thread
/// saves nothing.
#[test]
fn a_confirmation_the_agent_already_holds_reaches_its_pane() {
    let (mut registry, _directory, mut request) = fixture();
    let codex = unnamed_codex_agent(&mut registry, &mut request, "first-request");
    assert!(
        registry
            .adopt_authenticated_agent_session(
                &[HostedSession::Chat(codex.unnamed.clone())],
                &HostedSession::Chat(codex.named.clone()),
            )
            .unwrap()
    );
    registry
        .apply(&ModelEdit::SeedView {
            scope: codex.scope.clone(),
            panes: vec![chat_pane(codex.pane, &codex.unnamed)],
            closed: vec![],
        })
        .unwrap();
    forget_pane_thread(&registry, codex.pane);
    let confirm = |registry: &mut Registry, thread: &str| {
        crate::host::agent_execution::persist_confirmed_identity(
            registry,
            &codex.unnamed,
            Some(thread.into()),
            codex.named.native_continuity.clone(),
            crate::host::agent_execution::IdentityPublication::Live,
        )
        .unwrap()
    };
    assert!(!confirm(&mut registry, &uuid::Uuid::new_v4().to_string()));
    assert_eq!(saved_chat_pane(&registry, codex.pane).1, None);
    let thread = codex.named.launch.session_id.clone().unwrap();
    assert!(confirm(&mut registry, &thread));
    assert_eq!(
        saved_chat_pane(&registry, codex.pane),
        (codex.named.clone(), Some(thread.clone()))
    );
    assert!(
        !confirm(&mut registry, &thread),
        "repeating changes nothing"
    );
}

#[test]
fn late_identity_confirmation_keeps_a_stopped_agent_stopped() {
    use crate::host::agent_execution::{IdentityPublication, persist_confirmed_identity};

    let (mut registry, _directory, mut request) = fixture();
    let codex = unnamed_codex_agent(&mut registry, &mut request, "stopped-before-identity");
    let source = HostedSession::Chat(codex.unnamed.clone());
    assert!(registry.stop_agent_process(&source, 2).unwrap());

    assert!(
        !persist_confirmed_identity(
            &mut registry,
            &codex.unnamed,
            codex.named.launch.session_id,
            codex.named.native_continuity,
            IdentityPublication::Live,
        )
        .unwrap()
    );
    assert!(registry.agent_process_ended(codex.agent).unwrap());
}

/// 0.2.19 saves no name for an Oh My Pi conversation that no window shows, but
/// tells it to the update that kills it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn an_agent_is_given_the_name_a_killed_daemon_kept_to_itself() {
    use crate::{
        chat::{NativeContinuity, Session},
        model::CardId,
        update::EndedName,
        workspace_model::views::Scope,
    };
    let bound = |chat: &Session| {
        let (mut registry, directory, request) = fixture();
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        let (agent, source) = (accepted.agent.id, HostedSession::Chat(chat.clone()));
        registry.bind_agent(agent, None, source.clone()).unwrap();
        registry.register_agent_authority(&source).unwrap();
        let pane = CardId::from_uuid(agent.as_uuid());
        registry
            .apply(&ModelEdit::SeedView {
                scope: Scope::Channel(accepted.agent.channel().unwrap()),
                panes: vec![chat_pane(pane, chat)],
                closed: vec![],
            })
            .unwrap();
        (registry, directory, agent, pane)
    };
    let HostedSession::Chat(mut unnamed) = source() else {
        unreachable!()
    };
    unnamed.launch.provider = Provider::Omp;
    unnamed.launch.session_id = None;
    let (first, later) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let ended = |chat, provider, conversation: uuid::Uuid| EndedName {
        chat,
        provider,
        conversation: conversation.to_string(),
    };
    let known = ended(unnamed.id, Provider::Omp, first);

    let (mut registry, _directory, agent, pane) = bound(&unnamed);
    let saved = |registry: &Registry| registry.agent(agent).unwrap().session;
    for other in [
        ended(TerminalId::new(), Provider::Omp, first),
        ended(unnamed.id, Provider::Claude, first),
    ] {
        assert!(!registry.name_ended_conversation(&other).unwrap());
    }
    assert_eq!(saved(&registry), Some(HostedSession::Chat(unnamed.clone())));
    let mut named = unnamed.clone();
    named.launch.session_id = Some(first.to_string());
    assert!(registry.name_ended_conversation(&known).unwrap());
    // One that is saved stays.
    let later = ended(unnamed.id, Provider::Omp, later);
    assert!(!registry.name_ended_conversation(&later).unwrap());
    assert_eq!(saved(&registry), Some(HostedSession::Chat(named.clone())));
    // A window opens the chat from its pane.
    assert_eq!(
        saved_chat_pane(&registry, pane),
        (named, Some(first.to_string()))
    );

    // A helper that lives on is known by what it was started with.
    unnamed.native_continuity = NativeContinuity::RetainedClaudeActor { protocol: 2 };
    let (mut registry, _directory, agent, pane) = bound(&unnamed);
    assert!(!registry.name_ended_conversation(&known).unwrap());
    let kept = registry.agent(agent).unwrap().session;
    assert_eq!(kept, Some(HostedSession::Chat(unnamed.clone())));
    assert_eq!(saved_chat_pane(&registry, pane), (unnamed, None));
}

/// A Claude conversation can be cleared or replaced under the same process,
/// so a write dropping a Claude pane's ID stands, and neither the pane nor
/// its agent's record gives the ID back.
#[test]
fn a_claude_pane_that_drops_its_conversation_is_not_given_it_back() {
    use crate::workspace_model::views::{Change, Scope};
    let (mut registry, _directory, request) = fixture();
    let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let HostedSession::Chat(mut named) = source() else {
        unreachable!()
    };
    named.native_continuity = crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
    registry
        .bind_agent(accepted.agent.id, None, HostedSession::Chat(named.clone()))
        .unwrap();
    let mut cleared = named.clone();
    cleared.launch.session_id = None;
    assert!(crate::chat::is_confirmed_identity_update(&cleared, &named));
    let scope = Scope::Channel(accepted.agent.channel().unwrap());
    let pane = crate::model::CardId::from_uuid(accepted.agent.id.as_uuid());
    registry
        .apply(&ModelEdit::SeedView {
            scope: scope.clone(),
            panes: vec![chat_pane(pane, &cleared)],
            closed: vec![],
        })
        .unwrap();
    assert_eq!(saved_chat_pane(&registry, pane), (cleared.clone(), None));
    assert!(
        !registry.learn_saved_pane_identity(&named).unwrap(),
        "the agent's record does not name the pane's conversation"
    );
    assert_eq!(registry.save_agent_pane_identities().written, Vec::new());

    let view = registry.view_snapshot(&scope).unwrap().0.unwrap();
    let before = view.panes[0].clone();
    registry
        .apply(&ModelEdit::ChangeView {
            scope: scope.clone(),
            expected_revision: view.revision,
            operation: uuid::Uuid::new_v4(),
            change: Change::Update {
                before: before.clone(),
                pane: chat_pane(pane, &named),
            },
        })
        .unwrap();
    let view = registry.view_snapshot(&scope).unwrap().0.unwrap();
    registry
        .apply(&ModelEdit::ChangeView {
            scope: scope.clone(),
            expected_revision: view.revision,
            operation: uuid::Uuid::new_v4(),
            change: Change::Update {
                before: view.panes[0].clone(),
                pane: chat_pane(pane, &cleared),
            },
        })
        .unwrap();
    assert_eq!(saved_chat_pane(&registry, pane), (cleared, None));
}

/// An automation's run that stopped is only read again, so its pane names its
/// conversation. One a person took over may have been cleared since its agent
/// last saved an ID, so that ID may name the conversation they left.
#[test]
fn a_stopped_run_names_its_conversation_unless_a_person_took_it_over() {
    use crate::workspace_model::views::Scope;
    for taken_over in [false, true] {
        let (mut registry, _directory, request) = fixture();
        let automation = Origin::Automation {
            id: uuid::Uuid::new_v4(),
        };
        let accepted = registry.submit_agent(&automation, &request, 1).unwrap();
        let HostedSession::Chat(mut named) = source() else {
            unreachable!()
        };
        named.native_continuity =
            crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
        let bound = HostedSession::Chat(named.clone());
        registry
            .bind_agent(accepted.agent.id, None, bound.clone())
            .unwrap();
        let mut unnamed = named.clone();
        unnamed.launch.session_id = None;
        let pane = crate::model::CardId::from_uuid(accepted.agent.id.as_uuid());
        registry
            .apply(&ModelEdit::SeedView {
                scope: Scope::Channel(accepted.agent.channel().unwrap()),
                panes: vec![chat_pane(pane, &unnamed)],
                closed: vec![],
            })
            .unwrap();
        if taken_over {
            registry
                .claim_agent_interaction(accepted.agent.id, None)
                .unwrap();
        }
        assert_eq!(saved_chat_pane(&registry, pane).1, None);
        assert!(registry.stop_agent_process(&bound, 2).unwrap());
        assert!(registry.agent_process_ended(accepted.agent.id).unwrap());
        let expected = if taken_over { unnamed } else { named.clone() };
        assert_eq!(saved_chat_pane(&registry, pane).0, expected);
        // Nor does the next start bring it back.
        assert_eq!(registry.save_agent_pane_identities().written, Vec::new());
        assert_eq!(saved_chat_pane(&registry, pane).0, expected);
    }
}

/// The provider can name the thread while the launch is still pending,
/// with a pane already showing that launch; binding saves the ID to both.
#[test]
fn binding_saves_an_identity_confirmed_during_the_pending_launch_to_the_pane() {
    let (mut registry, _directory, mut request) = fixture();
    if let Destination::New(spec) = &mut request.destination {
        spec.provider = Provider::Codex;
    }
    let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let unnamed = owned_codex();
    let mut named = with_thread(&unnamed, &uuid::Uuid::new_v4().to_string());
    named.native_continuity = crate::chat::NativeContinuity::Durable {
        provider_version: "0.157.1".into(),
    };
    let initial = HostedSession::Chat(unnamed.clone());
    registry
        .reserve_agent_launch(accepted.agent.id, &initial)
        .unwrap();
    let pane = crate::model::CardId::from_uuid(accepted.agent.id.as_uuid());
    registry
        .apply(&ModelEdit::SeedView {
            scope: crate::workspace_model::views::Scope::Channel(accepted.agent.channel().unwrap()),
            panes: vec![chat_pane(pane, &unnamed)],
            closed: vec![],
        })
        .unwrap();
    registry
        .adopt_authenticated_agent_session(
            std::slice::from_ref(&initial),
            &HostedSession::Chat(named.clone()),
        )
        .unwrap();
    assert_eq!(saved_chat_pane(&registry, pane).1, None);
    let bound = registry
        .bind_agent(accepted.agent.id, None, initial)
        .unwrap();
    assert_eq!(bound.session, Some(HostedSession::Chat(named.clone())));
    let thread = named.launch.session_id.clone();
    assert_eq!(saved_chat_pane(&registry, pane), (named, thread));
}

/// A daemon start repairs the panes earlier daemons left without their
/// open agent's ID, and leaves alone what is not that same process.
#[test]
fn start_saves_open_agents_ids_only_to_panes_showing_their_process() {
    let (mut registry, _directory, mut request) = fixture();
    let damaged = unnamed_codex_agent(&mut registry, &mut request, "damaged");
    let closed = unnamed_codex_agent(&mut registry, &mut request, "closed");
    let reproved = unnamed_codex_agent(&mut registry, &mut request, "reproved");
    let mut drafted = reproved.unnamed.clone();
    drafted.proof = None;
    for codex in [&damaged, &closed, &reproved] {
        registry
            .apply(&ModelEdit::SeedView {
                scope: codex.scope.clone(),
                panes: vec![chat_pane(codex.pane, &codex.unnamed)],
                closed: vec![],
            })
            .unwrap();
        assert!(
            registry
                .adopt_authenticated_agent_session(
                    &[HostedSession::Chat(codex.unnamed.clone())],
                    &HostedSession::Chat(codex.named.clone()),
                )
                .unwrap()
        );
        forget_pane_thread(&registry, codex.pane);
    }
    registry
        .db
        .execute(
            "UPDATE panes SET descriptor = ?2 WHERE id = ?1",
            params![
                reproved.pane.to_string(),
                serde_json::to_string(&crate::model::CardKind::Chat(drafted.clone())).unwrap()
            ],
        )
        .unwrap();
    let closed_pane = saved_chat_pane(&registry, closed.pane);
    registry
        .db
        .execute(
            "UPDATE agents SET closed = 1 WHERE id = ?1",
            [closed.agent.to_string()],
        )
        .unwrap();

    let saved = registry.save_agent_pane_identities();
    assert_eq!(
        saved,
        PaneIdentityWriteback {
            written: vec![damaged.unnamed.id],
            ..Default::default()
        }
    );
    let thread = damaged.named.launch.session_id.clone();
    assert_eq!(
        saved_chat_pane(&registry, damaged.pane),
        (damaged.named.clone(), thread)
    );
    assert_eq!(saved_chat_pane(&registry, closed.pane), closed_pane);
    assert_eq!(saved_chat_pane(&registry, reproved.pane), (drafted, None));
    // A later start finds nothing more to save.
    assert_eq!(
        registry.save_agent_pane_identities(),
        PaneIdentityWriteback::default()
    );
}

#[test]
fn binding_preserves_identity_confirmed_during_pending_launch() {
    for provider in [Provider::Claude, Provider::Codex] {
        let (mut registry, _directory, request) = fixture();
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        let HostedSession::Chat(mut initial) = source() else {
            unreachable!()
        };
        let confirmed = initial.launch.session_id.take().unwrap();
        if provider == Provider::Codex {
            initial.launch.provider = provider;
            initial.launch.recipe.program = "codex".into();
            initial.launch.recipe.arguments = vec!["--remote".into(), "unix://".into()];
            let proof = initial.proof.clone().unwrap();
            assert!(
                initial.claim_owned_codex_listener(std::path::Path::new("/run/fixture"), &proof)
            );
        } else {
            initial.native_continuity =
                crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
        }
        let initial = HostedSession::Chat(initial);
        registry
            .reserve_agent_launch(accepted.agent.id, &initial)
            .unwrap();
        let mut learned = initial.clone();
        let HostedSession::Chat(chat) = &mut learned else {
            unreachable!()
        };
        chat.launch.session_id = Some(confirmed);
        if provider == Provider::Codex {
            chat.native_continuity = crate::chat::NativeContinuity::Durable {
                provider_version: "0.157.1".into(),
            };
        }
        registry
            .adopt_authenticated_agent_session(std::slice::from_ref(&initial), &learned)
            .unwrap();
        // The startup reply was captured before the daemon persisted confirmation.
        let bound = registry
            .bind_agent(accepted.agent.id, None, initial)
            .unwrap();
        assert_eq!(bound.session, Some(learned));
    }
}

#[test]
fn approved_directory_identity_survives_reopen_and_refuses_replacement() {
    let (mut registry, directory, request) = fixture();
    let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let identity = crate::agent_execution::DirectoryIdentity::from_metadata(
        &std::fs::metadata(directory.path()).unwrap(),
    );
    registry
        .pin_agent_directory(accepted.agent.id, identity)
        .unwrap();
    let changed = crate::agent_execution::DirectoryIdentity {
        inode: identity.inode.wrapping_add(1),
        ..identity
    };
    assert!(
        registry
            .pin_agent_directory(accepted.agent.id, changed)
            .is_err()
    );
    drop(registry);
    let registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    assert_eq!(
        registry.agent_directory(accepted.agent.id).unwrap(),
        Some(identity)
    );
    let context = crate::chat::protocol::ExecutionContext::restored(identity);
    context.verify_directory(directory.path()).unwrap();
    let replacement = tempfile::tempdir().unwrap();
    assert!(context.verify_directory(replacement.path()).is_err());
}

/// #4327: the directory a new agent was checked in is recorded in the
/// transaction that accepts it, so no accepted agent is without one, and a
/// later start that judges another directory records that one instead.
#[test]
fn a_new_agents_directory_is_recorded_as_it_is_accepted() {
    let (mut registry, directory, request) = fixture();
    let identity = crate::agent_execution::DirectoryIdentity::from_metadata(
        &std::fs::metadata(directory.path()).unwrap(),
    );
    let accepted = registry
        .submit_agent_with_spec(
            &Origin::User,
            &request,
            Selection {
                directory: Some(identity),
                ..Default::default()
            },
            None,
            1,
        )
        .unwrap();
    assert_eq!(
        registry.agent_directory(accepted.agent.id).unwrap(),
        Some(identity)
    );
    // Repeating the request accepts nothing new and records nothing.
    let other = crate::agent_execution::DirectoryIdentity {
        inode: identity.inode.wrapping_add(1),
        ..identity
    };
    let repeated = registry
        .submit_agent_with_spec(
            &Origin::User,
            &request,
            Selection {
                directory: Some(other),
                ..Default::default()
            },
            None,
            2,
        )
        .unwrap();
    assert!(!repeated.created);
    assert_eq!(
        registry.agent_directory(accepted.agent.id).unwrap(),
        Some(identity)
    );
    registry
        .record_agent_directory(accepted.agent.id, other)
        .unwrap();
    assert_eq!(
        registry.agent_directory(accepted.agent.id).unwrap(),
        Some(other)
    );
}

/// A first message's files are accepted with it, and a retry, whose files are
/// kept at other paths, is still the same request.
#[test]
fn a_first_message_keeps_its_attachments_and_a_retry_changes_none() {
    let (mut registry, _directory, request) = fixture();
    let attached = |path: &str| vec![crate::chat::Attachment::file(path)];
    let first = attached("/uploads/1/notes.pdf");
    let submit = |registry: &mut Registry, attachments: &[crate::chat::Attachment], now| {
        registry
            .submit_agent_with_spec(
                &Origin::User,
                &request,
                Selection {
                    attachments,
                    ..Default::default()
                },
                None,
                now,
            )
            .unwrap()
    };
    let accepted = submit(&mut registry, &first, 1);
    let run = accepted.run.id;
    assert_eq!(registry.agent_request(run).unwrap(), request);
    assert_eq!(registry.agent_request_attachments(run).unwrap(), first);

    let again = submit(&mut registry, &attached("/uploads/2/notes.pdf"), 2);
    assert!(!again.created);
    assert_eq!(again.run.id, run);
    assert_eq!(registry.agent_request_attachments(run).unwrap(), first);
    // As does one that names none, once the phone's files are gone.
    assert_eq!(
        registry
            .submit_agent(&Origin::User, &request, 3)
            .unwrap()
            .run
            .id,
        run
    );
}

/// The first prompt sent again after its provider asked to sign in has what
/// it carried, and only for its own agent.
#[test]
fn a_first_prompt_sent_again_after_sign_in_carries_what_it_did() {
    let (mut registry, _directory, request) = fixture();
    let files = vec![
        crate::chat::Attachment::file("/uploads/1/notes.pdf"),
        crate::chat::Attachment::file("/uploads/2/build \"log\".txt"),
    ];
    let mut failed = |key: &str| {
        let accepted = registry
            .submit_agent_with_spec(
                &Origin::User,
                &Submit {
                    idempotency_key: key.into(),
                    ..request.clone()
                },
                Selection {
                    attachments: &files,
                    ..Default::default()
                },
                None,
                1,
            )
            .unwrap();
        registry
            .bind_agent(accepted.agent.id, None, source())
            .unwrap();
        let started = registry
            .update_agent_run(
                accepted.run.id,
                accepted.run.revision,
                Update::Started {
                    provider_key: key.into(),
                },
                2,
            )
            .unwrap();
        registry
            .update_agent_run(
                accepted.run.id,
                started.revision,
                Update::Finished {
                    state: State::Failed,
                    result: ResultSummary::default(),
                },
                3,
            )
            .unwrap();
        accepted
    };
    let [first, other, third] = ["first", "other", "third"].map(&mut failed);
    let mut resent = |agent, run| {
        let accepted = registry
            .submit_agent(
                &Origin::User,
                &Submit {
                    name: None,
                    destination: Destination::Existing(agent),
                    prompt: request.prompt.clone(),
                    idempotency_key: format!("{RESUMED_SIGN_IN_KEY}{run}"),
                },
                4,
            )
            .unwrap();
        registry.agent_request_attachments(accepted.run.id).unwrap()
    };
    assert_eq!(resent(first.agent.id, first.run.id), files);
    assert!(resent(other.agent.id, third.run.id).is_empty());
}

/// A channel beside the agent's own, to move its pane into: worktree
/// views take no new pane.
fn other_channel(
    registry: &mut Registry,
    repository: &std::path::Path,
) -> crate::workspace_model::views::Scope {
    let id = ChannelId::new();
    registry
        .apply(&ModelEdit::CreateChannel {
            id,
            repository: repository.into(),
            title: "Other".into(),
            title_source: Default::default(),
            checkout: None,
        })
        .unwrap();
    crate::workspace_model::views::Scope::Channel(id)
}

pub(super) fn fixture() -> (Registry, tempfile::TempDir, Submit) {
    let parent = std::env::temp_dir().canonicalize().unwrap();
    let directory = tempfile::tempdir_in(parent).unwrap();
    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    let repository = directory.path().to_owned();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: repository.clone(),
            name: "Fixture".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let request = Submit {
        name: None,
        destination: Destination::New(Spec {
            provider: Provider::Claude,
            account: None,
            target: Target {
                repository: repository.clone(),
                directory: repository,
                placement: None,
            },
            surface: Surface::Chat,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        }),
        prompt: "Read the fixture".into(),
        idempotency_key: "first-request".into(),
    };
    (registry, directory, request)
}

/// A registry with a Git project of one linked worktree, and a request
/// for an agent placed in the checkout at `path`.
fn checkout_fixture() -> (
    Registry,
    tempfile::TempDir,
    crate::workspace_model::CheckoutFixture,
    impl Fn(&std::path::Path, &str) -> Submit,
) {
    let directory = tempfile::tempdir().unwrap();
    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    let checkout = crate::workspace_model::CheckoutFixture::new();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: checkout.repository.clone(),
            name: "Fixture".into(),
            kind: ProjectKind::Git,
        })
        .unwrap();
    let repository = checkout.repository.clone();
    let request = move |path: &std::path::Path, key: &str| Submit {
        name: None,
        destination: Destination::New(Spec {
            provider: Provider::Claude,
            account: None,
            target: Target {
                repository: repository.clone(),
                directory: path.into(),
                placement: Some(Placement::Worktree {
                    repository: repository.clone(),
                    path: path.into(),
                }),
            },
            surface: Surface::Chat,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        }),
        prompt: "Read the fixture".into(),
        idempotency_key: key.into(),
    };
    (registry, directory, checkout, request)
}

/// Worktree strips take no new pane, so an agent placed in a linked
/// worktree, however its path is spelled, starts in that worktree's one
/// channel, named after its branch; one placed in the main checkout
/// starts a channel of its own, as one placed nowhere does.
#[test]
fn work_placed_in_a_worktree_starts_in_its_checkouts_channel() {
    let (mut registry, _directory, checkout, request) = checkout_fixture();
    let linked = registry
        .submit_agent(&Origin::User, &request(&checkout.linked, "linked"), 1)
        .unwrap();
    let channel = linked.agent.channel().expect("the worktree's channel");
    assert_eq!(
        linked.agent.spec.target.placement,
        Some(Placement::Channel(channel))
    );
    let alias = checkout.directory.path().join("alias");
    std::os::unix::fs::symlink(&checkout.linked, &alias).unwrap();
    for (path, key) in [(alias, "alias"), (checkout.linked.join("."), "dot")] {
        let again = registry
            .submit_agent(&Origin::User, &request(&path, key), 2)
            .unwrap();
        assert_eq!(again.agent.channel(), Some(channel), "{key}");
    }
    let model = registry.model().unwrap();
    assert_eq!(model.channels.len(), 1);
    assert_eq!(
        model.channels[0].checkout.as_deref(),
        Some(checkout.linked.as_path())
    );
    assert_eq!(model.channels[0].title, "feature");

    let main = registry
        .submit_agent(&Origin::User, &request(&checkout.main, "main"), 3)
        .unwrap();
    let own = main.agent.channel().expect("a channel of its own");
    let model = registry.model().unwrap();
    assert_eq!(model.channels.len(), 2);
    let own = model.channels.iter().find(|c| c.id == own).unwrap();
    assert_eq!(own.checkout, None);
    assert_eq!(own.title, "Read the fixture");
}

/// A placement in a directory that is no checkout of the project is
/// refused, and the refusal leaves no channel behind.
#[test]
fn a_refused_worktree_placement_leaves_no_channel() {
    let (mut registry, _directory, checkout, request) = checkout_fixture();
    let elsewhere = tempfile::tempdir().unwrap();
    for path in [
        elsewhere.path().to_owned(),
        checkout.directory.path().join("gone"),
    ] {
        assert!(
            registry
                .submit_agent(&Origin::User, &request(&path, "elsewhere"), 1)
                .is_err(),
            "{path:?}"
        );
    }
    assert!(registry.model().unwrap().channels.is_empty());
}

#[test]
fn implicit_agent_channel_is_created_once_through_retry_and_closes_with_its_project() {
    let (mut registry, directory, request) = fixture();
    let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let channel = accepted.agent.channel().unwrap();
    let retried = registry.submit_agent(&Origin::User, &request, 2).unwrap();
    assert!(!retried.created);
    assert_eq!(retried.agent.id, accepted.agent.id);
    assert_eq!(retried.run.id, accepted.run.id);
    let model = registry.model().unwrap();
    assert_eq!(model.channels.len(), 1);
    assert_eq!(model.channels[0].id, channel);
    registry
        .apply(&ModelEdit::CloseProject {
            repository: directory.path().into(),
        })
        .unwrap();
    assert!(registry.model().unwrap().channels.is_empty());
}

#[test]
fn failed_implicit_agent_acceptance_rolls_back_its_channel() {
    let (mut registry, _directory, request) = fixture();
    let before = registry.model().unwrap();
    registry
        .db
        .execute_batch(
            "CREATE TEMP TRIGGER refuse_run BEFORE INSERT ON main.agent_runs
             BEGIN SELECT RAISE(ABORT, 'fixture run failure'); END;",
        )
        .unwrap();
    let error = registry
        .submit_agent(&Origin::User, &request, 1)
        .unwrap_err();
    assert!(error.to_string().contains("fixture run failure"));
    let after = registry.model().unwrap();
    assert_eq!(after.sequence, before.sequence);
    assert!(after.channels.is_empty() && after.agents.is_empty());
    registry
        .db
        .execute_batch("DROP TRIGGER temp.refuse_run;")
        .unwrap();
    assert!(
        registry
            .submit_agent(&Origin::User, &request, 2)
            .unwrap()
            .created
    );
}

/// A new agent placed in the main checkout's strip starts in a channel of
/// its own, with or without the strip; only an agent the startup repair
/// left in a strip still needs that strip open for a follow-up.
#[test]
fn a_worktree_placement_starts_in_a_channel_and_follow_ups_need_the_open_strip() {
    let (mut registry, directory, mut request) = fixture();
    let scope = Placement::Worktree {
        repository: directory.path().into(),
        path: directory.path().into(),
    };
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.target.placement = Some(scope.clone());
    let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let channel = accepted.agent.channel().expect("a channel of its own");
    assert_eq!(registry.model().unwrap().channels.len(), 1);
    assert_eq!(registry.model().unwrap().channels[0].id, channel);

    registry
        .apply(&ModelEdit::SeedView {
            scope: scope.clone(),
            panes: vec![],
            closed: vec![],
        })
        .unwrap();
    require_placement(&registry.db, &scope, directory.path()).unwrap();
    let foreign = tempfile::tempdir().unwrap();
    assert!(require_placement(&registry.db, &scope, foreign.path()).is_err());
    let missing = Placement::Worktree {
        repository: directory.path().into(),
        path: directory.path().join("missing-view"),
    };
    assert!(require_placement(&registry.db, &missing, directory.path()).is_err());
    registry
        .db
        .execute(
            "DELETE FROM view_scopes WHERE id=?1",
            [super::super::views::store::scope_id(&registry.db, &scope)
                .unwrap()
                .unwrap()],
        )
        .unwrap();
    assert!(
        require_placement(&registry.db, &scope, directory.path()).is_err(),
        "a removed view is never resurrected by a follow-up"
    );
    let mut retry = request.clone();
    retry.idempotency_key = "missing-view".into();
    let Destination::New(spec) = &mut retry.destination else {
        unreachable!()
    };
    spec.target.placement = Some(missing);
    assert!(registry.submit_agent(&Origin::User, &retry, 2).is_err());
    assert_eq!(registry.model().unwrap().agents.len(), 1);
    assert_eq!(registry.model().unwrap().channels.len(), 1);
}

#[test]
fn durable_legacy_channel_records_preserve_retry_identity_after_reopen() {
    let (mut registry, directory, request) = fixture();
    let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let mut old_agent = serde_json::to_value(&accepted.agent).unwrap();
    old_agent.as_object_mut().unwrap().remove("placement");
    old_agent["channel"] = serde_json::to_value(accepted.agent.channel().unwrap()).unwrap();
    old_agent["spec"]["target"]
        .as_object_mut()
        .unwrap()
        .remove("placement");
    old_agent["spec"]["target"]["channel"] = serde_json::Value::Null;
    let mut old_request = serde_json::to_value(&request).unwrap();
    let target = &mut old_request["destination"]["New"]["target"];
    target.as_object_mut().unwrap().remove("placement");
    target["channel"] = serde_json::Value::Null;
    registry
        .db
        .execute(
            "UPDATE agents SET record=?2 WHERE id=?1",
            params![accepted.agent.id.to_string(), old_agent.to_string()],
        )
        .unwrap();
    registry
        .db
        .execute(
            "UPDATE agent_runs SET request=?2 WHERE id=?1",
            params![accepted.run.id.to_string(), old_request.to_string()],
        )
        .unwrap();
    drop(registry);
    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    let retried = registry.submit_agent(&Origin::User, &request, 2).unwrap();
    assert!(!retried.created);
    assert_eq!(retried.agent, accepted.agent);
    assert_eq!(retried.run.id, accepted.run.id);
    assert_eq!(registry.model().unwrap().channels.len(), 1);
}

#[test]
fn legacy_registry_migrates_names_and_enforces_uniqueness_at_the_store() {
    let (mut registry, _directory, request) = fixture();
    let first = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let mut legacy = serde_json::to_value(&first.agent).unwrap();
    legacy.as_object_mut().unwrap().remove("name");
    registry
        .db
        .execute(
            "UPDATE agents SET record=?2 WHERE id=?1",
            params![first.agent.id.to_string(), legacy.to_string()],
        )
        .unwrap();
    let legacy = super::super::automation_proposals::published_fixture_from_rows(&registry, 9);
    drop(registry);
    let mut registry = Registry::at(&legacy).unwrap();
    assert_eq!(registry.agent(first.agent.id).unwrap().name, None);
    let mut named = request;
    named.name = Some("reviewer".into());
    named.idempotency_key = "named".into();
    let named = registry.submit_agent(&Origin::User, &named, 2).unwrap();
    let mut changed = first.agent;
    changed.name = named.agent.name;
    assert!(
        registry
            .db
            .execute(
                "UPDATE agents SET record=?2 WHERE id=?1",
                params![changed.id.to_string(), encode(&changed).unwrap()]
            )
            .is_err()
    );
    assert_eq!(registry.agent(changed.id).unwrap().name, None);
}

#[test]
fn invalid_names_are_rejected_before_acceptance() {
    let (mut registry, _directory, mut request) = fixture();
    for name in [
        "",
        "Reviewer",
        "1reviewer",
        "two words",
        "équipe",
        "../reviewer",
        "abcdef00-0000-4000-8000-000000000001",
        &"x".repeat(65),
    ] {
        request.name = Some(name.into());
        assert!(
            registry.submit_agent(&Origin::User, &request, 1).is_err(),
            "{name:?}"
        );
    }
    assert!(registry.agents(None).unwrap().is_empty());
    request.name = Some("reviewer-2_api".into());
    assert!(registry.submit_agent(&Origin::User, &request, 2).is_ok());
}

#[test]
fn an_unnamed_agent_is_labelled_by_its_task_alone() {
    // `cagents agent spawn` without `--name`, as the website scene's
    // Codex chat is started: its panes and chips read as its task, not
    // as the placeholder "an agent · task".
    let (mut registry, _directory, mut request) = fixture();
    request.prompt = "Add a regression test for the refresh race.\nThen run it".into();
    let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    assert_eq!(
        registry.agent_labels().unwrap(),
        vec![(
            accepted.agent.id,
            "Add a regression test for the refresh race".into()
        )]
    );
}

#[test]
fn unloaded_agent_labels_use_the_first_accepted_task_and_survive_reconnect() {
    use crate::workspace_model::metadata::{Query, Reply};

    let (mut registry, directory, mut request) = fixture();
    request.name = Some("reviewer".into());
    request.prompt = "Review the one-row cards\nCheck the narrow layout too".into();
    let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    assert!(accepted.agent.session.is_none());
    assert!(registry.model().unwrap().views.is_empty());
    let expected = vec![(
        accepted.agent.id,
        "reviewer · Review the one-row cards".into(),
    )];
    assert_eq!(registry.agent_labels().unwrap(), expected);

    request.name = None;
    request.destination = Destination::Existing(accepted.agent.id);
    request.idempotency_key = "follow-up".into();
    request.prompt = "A later task does not rename the agent".into();
    registry.submit_agent(&Origin::User, &request, 2).unwrap();
    drop(registry);

    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    assert_eq!(registry.agent_labels().unwrap(), expected);
    let identity = registry.model().unwrap().identity;
    assert_eq!(
        registry.metadata(Query::AgentLabels).unwrap(),
        Reply::AgentLabels {
            identity,
            labels: expected,
        }
    );
    for run in registry.unfinished_agent_runs(accepted.agent.id).unwrap() {
        registry.cancel_agent_run_at_close(&run, 3).unwrap();
    }
    registry
        .close_agent(&Origin::User, accepted.agent.id)
        .unwrap();
    assert!(registry.agent_labels().unwrap().is_empty());
}

#[test]
fn names_are_durable_owner_scoped_retry_stable_and_reusable_after_close() {
    let (mut registry, directory, mut request) = fixture();
    request.name = Some("reviewer".into());
    let first = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    assert!(registry.claim_agent_dispatch(&first, 1).unwrap());
    assert_eq!(first.agent.name.as_deref(), Some("reviewer"));
    assert_eq!(
        registry
            .submit_agent(&Origin::User, &request, 2)
            .unwrap()
            .agent
            .id,
        first.agent.id
    );
    request.idempotency_key = "second".into();
    let before = registry.model().unwrap();
    assert!(
        registry
            .submit_agent(&Origin::User, &request, 3)
            .unwrap_err()
            .to_string()
            .contains("named reviewer")
    );
    assert_eq!(
        registry.model().unwrap(),
        before,
        "name rejection reserves no channel or capacity"
    );
    let other = Origin::Automation {
        id: uuid::Uuid::new_v4(),
    };
    assert!(registry.submit_agent(&other, &request, 4).is_ok());
    drop(registry);
    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    assert_eq!(registry.agent(first.agent.id).unwrap().name, request.name);
    assert!(registry.submit_agent(&Origin::User, &request, 5).is_err());
    registry.interrupt_unproven_agent_runs(6).unwrap();
    registry.close_agent(&Origin::User, first.agent.id).unwrap();
    let replacement = registry.submit_agent(&Origin::User, &request, 7).unwrap();
    assert_ne!(replacement.agent.id, first.agent.id);
    assert_eq!(replacement.agent.name, request.name);
    let mut legacy = serde_json::to_value(&request).unwrap();
    legacy.as_object_mut().unwrap().remove("name");
    assert_eq!(serde_json::from_value::<Submit>(legacy).unwrap().name, None);
    let mut legacy = serde_json::to_value(&first.agent).unwrap();
    legacy.as_object_mut().unwrap().remove("name");
    assert_eq!(serde_json::from_value::<Agent>(legacy).unwrap().name, None);
}

#[test]
fn failed_acceptance_rolls_back_its_fresh_channel_and_capacity_reservation() {
    let (mut registry, _directory, request) = fixture();
    let before = registry.model().unwrap();
    registry
        .db
        .execute_batch(
            "CREATE TRIGGER refuse_run BEFORE INSERT ON agent_runs
             BEGIN SELECT RAISE(ABORT, 'fixture write failure'); END;",
        )
        .unwrap();
    assert!(
        registry
            .submit_agent(&Origin::User, &request, 10)
            .unwrap_err()
            .to_string()
            .contains("fixture write failure")
    );
    assert_eq!(registry.model().unwrap(), before);
    assert_eq!(
        registry
            .db
            .query_row("SELECT count(*) FROM agents", [], |row| row
                .get::<_, u64>(0))
            .unwrap(),
        0
    );
    registry
        .db
        .execute_batch("DROP TRIGGER refuse_run")
        .unwrap();
    assert!(
        registry
            .submit_agent(&Origin::User, &request, 20)
            .unwrap()
            .created
    );
}

#[test]
fn future_registry_schema_is_refused_without_modifying_it() {
    let (registry, directory, _) = fixture();
    let future_version = super::super::SCHEMA_VERSION + 1;
    registry
        .db
        .pragma_update(None, "user_version", future_version)
        .unwrap();
    drop(registry);
    let path = directory.path().join("model.sqlite3");
    let error = Registry::at(&path)
        .err()
        .expect("future schema must be refused");
    assert!(error.contains("newer"));
    let db = Connection::open(path).unwrap();
    assert_eq!(
        db.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
            .unwrap(),
        future_version
    );
}

#[test]
fn acceptance_is_durable_and_retries_do_not_create_another_channel_or_run() {
    let (mut registry, directory, mut request) = fixture();
    assert_eq!(
        registry
            .db
            .pragma_query_value(None, "synchronous", |row| row.get::<_, i64>(0))
            .unwrap(),
        2
    );
    let accepted = registry.submit_agent(&Origin::User, &request, 10).unwrap();
    assert!(accepted.created);
    assert_eq!(accepted.run.state, State::Accepted);
    drop(registry);
    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    assert_eq!(
        registry
            .db
            .pragma_query_value(None, "synchronous", |row| row.get::<_, i64>(0))
            .unwrap(),
        2
    );
    let retried = registry.submit_agent(&Origin::User, &request, 20).unwrap();
    assert!(!retried.created);
    assert_eq!(retried.agent, accepted.agent);
    assert_eq!(retried.run, accepted.run);
    assert_eq!(registry.model().unwrap().channels.len(), 1);
    request.prompt = "Different effects".into();
    assert!(
        registry
            .submit_agent(&Origin::User, &request, 30)
            .unwrap_err()
            .to_string()
            .contains("different")
    );
    assert_eq!(registry.model().unwrap().channels.len(), 1);
}

#[test]
fn committed_dispatch_claim_is_once_only_and_restart_never_reauthorizes_it() {
    let old_proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("old"),
    };
    let new_proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("new"),
    };

    // 1. Legacy unmarked claim fails closed on restart and never reauthorizes.
    let (mut registry, directory, mut request) = fixture();
    let accepted = registry.submit_agent(&Origin::User, &request, 10).unwrap();
    assert!(registry.claim_agent_dispatch(&accepted, 11).unwrap());
    assert!(!registry.claim_agent_dispatch(&accepted, 12).unwrap());
    drop(registry);
    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    assert!(!registry.claim_agent_dispatch(&accepted, 13).unwrap());
    registry
        .interrupt_unproven_agent_runs_except(
            14,
            &Retained {
                current_proof: Some(new_proof.clone()),
                allow_claim_recovery: true,
                holder_scan_ok: true,
                ..Retained::default()
            },
        )
        .unwrap();
    assert_eq!(
        registry.agent_run(accepted.run.id).unwrap().state,
        State::Interrupted
    );
    assert!(registry.claim_agent_dispatch(&accepted, 15).is_err());
    let retry = registry.submit_agent(&Origin::User, &request, 16).unwrap();
    assert!(!retry.created);
    assert!(!registry.claim_agent_dispatch(&retry, 17).unwrap());

    // 2. Staged PreLaunch claim (before mark_agent_launch_spawning) retracts on
    //    restart to UNSENT, and stale CAS calls with the old claim are blocked.
    request.idempotency_key = "staged-pre-launch".into();
    let staged = registry.submit_agent(&Origin::User, &request, 20).unwrap();
    let mut stale_claim = registry
        .claim_agent_dispatch_staged(&staged, &old_proof, 21)
        .unwrap()
        .expect("staged claim");
    assert_eq!(stale_claim.stage, ClaimStage::PreLaunch);
    assert_eq!(stale_claim.session_id, None);
    assert!(
        registry
            .claim_agent_dispatch_staged(&staged, &old_proof, 22)
            .unwrap()
            .is_none()
    );
    registry
        .interrupt_unproven_agent_runs_except(
            23,
            &Retained {
                current_proof: Some(new_proof.clone()),
                allow_claim_recovery: true,
                holder_scan_ok: true,
                ..Retained::default()
            },
        )
        .unwrap();
    let retracted = registry.agent_run(staged.run.id).unwrap();
    assert_eq!(retracted.state, State::Accepted);
    assert_eq!(retracted.revision, staged.run.revision + 1);
    assert!(registry.agent_run_is_queued(staged.run.id).unwrap());
    // Double-start guard: stale PreLaunchClaim cannot reserve or advance.
    let stale_session = source();
    assert_eq!(
        registry
            .reserve_agent_launch_for_claim(
                staged.agent.id,
                staged.run.id,
                &mut stale_claim,
                &stale_session,
            )
            .unwrap(),
        ClaimCas::Superseded
    );
    stale_claim.session_id = Some(stale_session.id());
    assert_eq!(
        registry
            .mark_agent_launch_spawning(staged.agent.id, staged.run.id, &mut stale_claim)
            .unwrap(),
        ClaimCas::Superseded
    );

    // 3. Past mark_agent_launch_spawning, with a helper on disk that nobody
    //    adopted: restart fails closed.
    let refreshed = Accepted {
        agent: registry.agent(staged.agent.id).unwrap(),
        run: retracted,
        created: true,
    };
    let mut spawning_claim = registry
        .claim_agent_dispatch_staged(&refreshed, &old_proof, 30)
        .unwrap()
        .expect("re-claimed");
    let mut spawning_session = source();
    if let HostedSession::Chat(chat) = &mut spawning_session {
        chat.proof = Some(old_proof.clone());
    }
    assert_eq!(
        registry
            .reserve_agent_launch_for_claim(
                refreshed.agent.id,
                refreshed.run.id,
                &mut spawning_claim,
                &spawning_session,
            )
            .unwrap(),
        ClaimCas::Applied
    );
    assert_eq!(
        registry
            .mark_agent_launch_spawning(refreshed.agent.id, refreshed.run.id, &mut spawning_claim,)
            .unwrap(),
        ClaimCas::Applied
    );
    assert_eq!(spawning_claim.stage, ClaimStage::Spawning);
    registry
        .interrupt_unproven_agent_runs_except(
            31,
            &Retained {
                current_proof: Some(new_proof.clone()),
                allow_claim_recovery: true,
                holder_scan_ok: true,
                occupied_sessions: BTreeSet::from([spawning_session.id()]),
                ..Retained::default()
            },
        )
        .unwrap();
    assert_eq!(
        registry.agent_run(refreshed.run.id).unwrap().state,
        State::Interrupted
    );
    assert!(!registry.agent_run_is_queued(refreshed.run.id).unwrap());

    // 4. Past commit_agent_send: restart fails closed even with an adopted chat.
    request.idempotency_key = "past-commit-send".into();
    let sent = registry.submit_agent(&Origin::User, &request, 40).unwrap();
    let mut bound_session = source();
    if let HostedSession::Chat(chat) = &mut bound_session {
        chat.proof = Some(old_proof.clone());
    }
    registry
        .bind_agent(sent.agent.id, None, bound_session.clone())
        .unwrap();
    let bound_accepted = Accepted {
        agent: registry.agent(sent.agent.id).unwrap(),
        run: sent.run,
        created: true,
    };
    let send_claim = registry
        .claim_agent_dispatch_staged(&bound_accepted, &old_proof, 41)
        .unwrap()
        .expect("pre-send claim");
    assert_eq!(send_claim.stage, ClaimStage::PreSend);
    assert_eq!(
        registry
            .commit_agent_send(bound_accepted.run.id, &send_claim)
            .unwrap(),
        ClaimCas::Applied
    );
    registry
        .interrupt_unproven_agent_runs_except(
            42,
            &Retained {
                current_proof: Some(new_proof),
                allow_claim_recovery: true,
                adopted_chats: vec![AdoptedChat {
                    session: bound_session,
                    actor: None,
                }],
                holder_scan_ok: true,
                ..Retained::default()
            },
        )
        .unwrap();
    assert_eq!(
        registry.agent_run(bound_accepted.run.id).unwrap().state,
        State::Interrupted
    );
}

#[test]
fn rejected_capacity_and_missing_channel_leave_no_partial_acceptance() {
    let (mut registry, _directory, mut request) = fixture();
    let automation = Origin::Automation {
        id: uuid::Uuid::new_v4(),
    };
    for index in 0..concurrency::DEFAULT_TOTAL {
        request.idempotency_key = index.to_string();
        registry.submit_agent(&automation, &request, 10).unwrap();
    }
    let model = registry.model().unwrap();
    request.idempotency_key = "over-limit".into();
    assert!(
        registry
            .submit_agent(&automation, &request, 20)
            .unwrap_err()
            .to_string()
            .contains("concurrency")
    );
    assert_eq!(registry.model().unwrap(), model);
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.target.placement = Some(Placement::Channel(ChannelId::new()));
    assert!(
        registry
            .submit_agent(
                &Origin::Automation {
                    id: uuid::Uuid::new_v4()
                },
                &request,
                20
            )
            .unwrap_err()
            .to_string()
            .contains("channel")
    );
    assert_eq!(registry.model().unwrap(), model);
}

fn finish_capacity_run(registry: &mut Registry, accepted: &Accepted) -> Run {
    let running = registry
        .update_agent_run(
            accepted.run.id,
            accepted.run.revision,
            Update::Started {
                provider_key: format!("fixture-turn-{}", accepted.run.id),
            },
            20,
        )
        .unwrap();
    registry
        .update_agent_run(
            running.id,
            running.revision,
            Update::Finished {
                state: State::Succeeded,
                result: Default::default(),
            },
            30,
        )
        .unwrap()
}

fn capacity_child_origin(registry: &mut Registry) -> Origin {
    let authority = registry.register_agent_authority(&source()).unwrap();
    let origin = registry.execution_origin(&authority).unwrap();
    assert!(matches!(origin, Origin::Child { .. }));
    origin
}

#[test]
fn user_retains_100_completed_conversations_with_names_ownership_and_retries() {
    let (mut registry, directory, mut request) = fixture();
    let origin = registry.execution_origin(&Authority::default()).unwrap();
    assert_eq!(origin, Origin::User);
    let mut completed = Vec::new();
    let mut first_request = None;
    for index in 0..100 {
        request.idempotency_key = format!("user-{index}");
        request.name = Some(format!("conversation-{index}"));
        let accepted = registry.submit_agent(&origin, &request, 10).unwrap();
        assert!(accepted.created);
        let finished = finish_capacity_run(&mut registry, &accepted);
        if index == 0 {
            first_request = Some(request.clone());
        }
        completed.push((accepted.agent, finished));
    }
    drop(registry);
    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    assert_eq!(registry.agents(Some(&origin)).unwrap().len(), 100);
    assert_eq!(registry.model().unwrap().channels.len(), 100);
    for (agent, run) in &completed {
        assert!(!agent.closed);
        assert_eq!(agent.origin, Origin::User);
        assert_eq!(registry.agent(agent.id).unwrap(), *agent);
        assert_eq!(registry.agent_run(run.id).unwrap(), *run);
        assert_eq!(run.state, State::Succeeded);
    }
    let first_request = first_request.unwrap();
    let retried = registry.submit_agent(&origin, &first_request, 40).unwrap();
    assert!(!retried.created);
    assert_eq!(retried.agent, completed[0].0);
    assert_eq!(retried.run, completed[0].1);
    let before = registry.model().unwrap();
    let mut changed = first_request.clone();
    changed.prompt = "Different work".into();
    assert!(
        registry
            .submit_agent(&origin, &changed, 41)
            .unwrap_err()
            .to_string()
            .contains("idempotency")
    );
    let mut duplicate_name = first_request;
    duplicate_name.idempotency_key = "duplicate-name".into();
    assert!(
        registry
            .submit_agent(&origin, &duplicate_name, 42)
            .unwrap_err()
            .to_string()
            .contains("named conversation-0")
    );
    let child = capacity_child_origin(&mut registry);
    let foreign = Submit {
        name: None,
        destination: Destination::Existing(completed[0].0.id),
        prompt: "Foreign caller".into(),
        idempotency_key: "foreign".into(),
    };
    assert!(
        registry
            .submit_agent(&child, &foreign, 43)
            .unwrap_err()
            .to_string()
            .contains("does not own")
    );
    assert_eq!(registry.model().unwrap(), before);
    assert_eq!(registry.agents(Some(&origin)).unwrap().len(), 100);
}

/// Slots bound what runs at once. Agents whose work is done stay open for
/// their owner to go back to, however many there are.
#[test]
fn finished_agents_left_open_never_stop_their_starter_from_starting_another() {
    let (mut registry, _directory, mut request) = fixture();
    let origin = capacity_child_origin(&mut registry);
    for index in 0..70 {
        request.idempotency_key = format!("delegated-{index}");
        let accepted = registry.submit_agent(&origin, &request, 10).unwrap();
        assert!(accepted.created);
        finish_capacity_run(&mut registry, &accepted);
    }
    let agents = registry.agents(Some(&origin)).unwrap();
    assert_eq!(agents.len(), 70);
    assert!(agents.iter().all(|agent| !agent.closed));
}

#[test]
fn any_one_caller_may_have_every_slot_with_uncertain_or_active_runs() {
    let limit = concurrency::DEFAULT_TOTAL;
    for kind in 0..3 {
        let (mut registry, _directory, mut request) = fixture();
        let origin = match kind {
            0 => registry.execution_origin(&Authority::default()).unwrap(),
            1 => capacity_child_origin(&mut registry),
            _ => Origin::Automation {
                id: uuid::Uuid::new_v4(),
            },
        };
        let mut holders = Vec::new();
        for index in 0..limit {
            request.idempotency_key = format!("active-{index}");
            let accepted = registry.submit_agent(&origin, &request, 10).unwrap();
            holders.push(Holder {
                agent: accepted.agent.id,
                run: accepted.run.id,
                state: [
                    State::Accepted,
                    State::Running,
                    State::Running, // Asked something and was answered.
                    State::Interrupted,
                ][index % 4],
            });
            match index % 4 {
                0 => {} // Accepted work still has an owner.
                1 | 2 => {
                    let run = registry
                        .update_agent_run(
                            accepted.run.id,
                            1,
                            Update::Started {
                                provider_key: format!("turn-{index}"),
                            },
                            11,
                        )
                        .unwrap();
                    if index % 4 == 2 {
                        let asked = registry
                            .update_agent_run(run.id, run.revision, Update::Waiting, 12)
                            .unwrap();
                        registry
                            .update_agent_run(run.id, asked.revision, Update::Resumed, 13)
                            .unwrap();
                    }
                }
                _ => {
                    registry
                        .bind_agent(accepted.agent.id, None, source_since_boot())
                        .unwrap();
                    registry
                        .update_agent_run(
                            accepted.run.id,
                            1,
                            Update::Finished {
                                state: State::Interrupted,
                                result: Default::default(),
                            },
                            12,
                        )
                        .unwrap();
                }
            }
        }
        assert!(
            !registry
                .submit_agent(&origin, &request, 15)
                .unwrap()
                .created
        );
        let before = registry.model().unwrap();
        request.idempotency_key = "one-more".into();
        let AcceptanceError::LimitReached(refusal) =
            registry.submit_agent(&origin, &request, 20).unwrap_err()
        else {
            panic!("one run more is refused");
        };
        assert_eq!(
            refusal,
            LimitReached {
                running: limit,
                limit,
                yours: limit,
                holders,
                // Every fourth of them, the last of each four.
                interrupted: limit / 4,
            }
        );
        assert_eq!(registry.model().unwrap(), before);
        assert_eq!(registry.agents(Some(&origin)).unwrap().len(), limit);
    }
}

/// A process this start of the computer issued, which may still run.
fn source_since_boot() -> HostedSession {
    let mut session = source();
    let HostedSession::Chat(chat) = &mut session else {
        unreachable!()
    };
    chat.proof.as_mut().unwrap().boot_id = crate::model::current_boot_id().unwrap();
    session
}

/// Agents whose provider waits for an answer hold no slot, so a message still
/// starts their idle owner. The answered runs go on at once, and nothing else
/// starts until the count is below the limit again.
#[test]
fn agents_stopped_on_a_question_leave_their_slots_to_a_message_for_their_owner() {
    let (mut registry, _directory, mut request) = fixture();
    registry.use_concurrency(concurrency::Setting::fixed(2));
    let (owner, source) = agent_in_a_turn(&mut registry, &request);
    let run = registry.agent_run(owner.run.id).unwrap();
    registry
        .update_agent_run(
            run.id,
            run.revision,
            Update::Finished {
                state: State::Succeeded,
                result: Default::default(),
            },
            2,
        )
        .unwrap();

    let asking: Vec<_> = (0..2)
        .map(|index| {
            request.idempotency_key = format!("asking-{index}");
            let accepted = registry.submit_agent(&Origin::User, &request, 3).unwrap();
            let started = Update::Started {
                provider_key: format!("asking-{index}"),
            };
            registry
                .update_agent_run(accepted.run.id, accepted.run.revision, started, 4)
                .unwrap()
        })
        .collect();
    let message = pending_message(&mut registry, &source, "They ask you", 5);
    assert!(matches!(
        hand_message(&mut registry, &owner.agent, &source, &message, 6),
        MessageHandoff::NoSlot
    ));

    let asked: Vec<_> = asking
        .iter()
        .map(|run| {
            registry
                .update_agent_run(run.id, run.revision, Update::Waiting, 7)
                .unwrap()
        })
        .collect();
    assert!(matches!(
        hand_message(&mut registry, &owner.agent, &source, &message, 8),
        MessageHandoff::Accepted(_)
    ));
    for run in &asked {
        let run = registry
            .update_agent_run(run.id, run.revision, Update::Resumed, 9)
            .unwrap();
        assert_eq!(run.state, State::Running);
    }

    request.idempotency_key = "one-more".into();
    let AcceptanceError::LimitReached(refusal) = registry
        .submit_agent(&Origin::User, &request, 10)
        .unwrap_err()
    else {
        panic!("answered runs hold their slots again");
    };
    assert_eq!((refusal.running, refusal.limit), (3, 2));
}

/// With every slot taken, a message whose sender waits for the answer still
/// starts its idle recipient, after what was sent to it earlier. Once nobody
/// waits any more, messages wait for a slot again.
#[test]
fn a_question_reaches_its_recipient_while_every_slot_is_taken() {
    let (mut registry, _directory, mut request) = fixture();
    registry.use_concurrency(concurrency::Setting::fixed(1));
    let (asked, source) = agent_in_a_turn(&mut registry, &request);
    let run = registry.agent_run(asked.run.id).unwrap();
    registry
        .update_agent_run(
            run.id,
            run.revision,
            Update::Finished {
                state: State::Succeeded,
                result: Default::default(),
            },
            2,
        )
        .unwrap();
    request.idempotency_key = "asker".into();
    registry.submit_agent(&Origin::User, &request, 3).unwrap();

    let report = pending_message(&mut registry, &source, "When you can", 4);
    let question = crate::agent_execution::mailbox::Message {
        id: crate::model::MessageId::new(),
        body: "Which one?".into(),
        wait_until_ms: Some(100),
        created_ms: 5,
        ..report.clone()
    };
    registry.post_message(&question).unwrap();

    assert!(matches!(
        hand_message(&mut registry, &asked.agent, &source, &report, 100),
        MessageHandoff::NoSlot
    ));
    assert!(matches!(
        hand_message(&mut registry, &asked.agent, &source, &question, 6),
        MessageHandoff::Behind
    ));
    assert!(matches!(
        hand_message(&mut registry, &asked.agent, &source, &report, 7),
        MessageHandoff::Accepted(_)
    ));
    assert!(matches!(
        hand_message(&mut registry, &asked.agent, &source, &question, 8),
        MessageHandoff::Accepted(_)
    ));
}

/// With every slot taken, a question already queued as a run behind a prompt
/// waiting for a slot admits the agent past the limit while the sender still
/// waits. Ordinary follow-ups, ordinary messages, expired questions, and
/// unrelated agents still respect the slot limit.
#[test]
fn a_delivered_question_behind_a_slot_waiting_prompt_admits_the_agent_past_the_limit() {
    use crate::agent_execution::mailbox::Message;
    use crate::model::MessageId;

    let (mut registry, _directory, mut request) = fixture();
    registry.use_concurrency(concurrency::Setting::fixed(1));
    let finish_idle = |registry: &mut Registry, accepted: &Accepted, at: u64| {
        let run = registry.agent_run(accepted.run.id).unwrap();
        registry
            .update_agent_run(
                run.id,
                run.revision,
                Update::Finished {
                    state: State::Succeeded,
                    result: Default::default(),
                },
                at,
            )
            .unwrap();
    };
    let (asked, source) = agent_in_a_turn(&mut registry, &request);
    finish_idle(&mut registry, &asked, 2);
    request.idempotency_key = "bystander".into();
    let (bystander, _bystander_source) = agent_in_a_turn(&mut registry, &request);
    finish_idle(&mut registry, &bystander, 3);
    request.idempotency_key = "asker".into();
    registry.submit_agent(&Origin::User, &request, 4).unwrap();

    let submit_waiting = |registry: &mut Registry, agent: AgentId, key: &str, at: u64| {
        registry
            .submit_agent_with_spec(
                &Origin::User,
                &follow_up(agent, key),
                Selection {
                    waits_for_slot: true,
                    ..Default::default()
                },
                None,
                at,
            )
            .unwrap()
    };
    let first = submit_waiting(&mut registry, asked.agent.id, "first", 5);
    let second = submit_waiting(&mut registry, asked.agent.id, "second", 5);
    let bystander_wait = submit_waiting(&mut registry, bystander.agent.id, "bystander-wait", 5);
    assert_eq!(first.run.result.diagnostic.as_deref(), Some(WAITS_FOR_SLOT));
    assert!(!registry.take_agent_slot(first.run.id, 6).unwrap());

    // An ordinary message handed behind `first` does not bypass the slot limit.
    let report = pending_message(&mut registry, &source, "When you can", 6);
    let MessageHandoff::Accepted(report_run) =
        hand_message(&mut registry, &asked.agent, &source, &report, 6)
    else {
        panic!("a message queued behind a waiting prompt becomes a waiting run");
    };
    assert_eq!(
        report_run.run.result.diagnostic.as_deref(),
        Some(WAITS_FOR_SLOT)
    );
    assert!(!registry.take_agent_slot(first.run.id, 7).unwrap());

    // A question handed behind `first` counts as delivered, and admits `asked`
    // past the limit while the sender still waits — but not after the deadline
    // and not for unrelated agents.
    let question = Message {
        id: MessageId::new(),
        body: "Which one?".into(),
        wait_until_ms: Some(100),
        created_ms: 7,
        ..report
    };
    registry.post_message(&question).unwrap();
    let MessageHandoff::Accepted(question_run) =
        hand_message(&mut registry, &asked.agent, &source, &question, 7)
    else {
        panic!("a question queued behind a waiting prompt becomes a waiting run");
    };
    assert_eq!(
        question_run.run.result.diagnostic.as_deref(),
        Some(WAITS_FOR_SLOT)
    );
    assert!(!registry.take_agent_slot(first.run.id, 100).unwrap());
    assert!(!registry.take_agent_slot(bystander_wait.run.id, 8).unwrap());
    assert!(registry.take_agent_slot(first.run.id, 8).unwrap());

    for run_id in [
        first.run.id,
        second.run.id,
        report_run.run.id,
        question_run.run.id,
    ] {
        assert_eq!(registry.agent_run(run_id).unwrap().result.diagnostic, None);
    }
    assert_eq!(
        registry
            .agent_run(bystander_wait.run.id)
            .unwrap()
            .result
            .diagnostic
            .as_deref(),
        Some(WAITS_FOR_SLOT)
    );
}

/// With every slot taken, a pending question left in an agent's inbox behind a
/// prompt waiting for a slot also admits that prompt past the limit while the
/// sender still waits.
#[test]
fn a_pending_question_behind_a_slot_waiting_prompt_admits_the_agent_past_the_limit() {
    use crate::agent_execution::mailbox::Message;
    use crate::model::MessageId;

    let (mut registry, _directory, mut request) = fixture();
    registry.use_concurrency(concurrency::Setting::fixed(1));
    let (asked, source) = agent_in_a_turn(&mut registry, &request);
    let run = registry.agent_run(asked.run.id).unwrap();
    registry
        .update_agent_run(
            run.id,
            run.revision,
            Update::Finished {
                state: State::Succeeded,
                result: Default::default(),
            },
            2,
        )
        .unwrap();
    request.idempotency_key = "asker".into();
    registry.submit_agent(&Origin::User, &request, 3).unwrap();

    let first = registry
        .submit_agent_with_spec(
            &Origin::User,
            &follow_up(asked.agent.id, "first"),
            Selection {
                waits_for_slot: true,
                ..Default::default()
            },
            None,
            4,
        )
        .unwrap();
    assert_eq!(first.run.result.diagnostic.as_deref(), Some(WAITS_FOR_SLOT));

    let report = pending_message(&mut registry, &source, "FYI", 5);
    assert!(!registry.take_agent_slot(first.run.id, 6).unwrap());

    let question = Message {
        id: MessageId::new(),
        body: "Which one?".into(),
        wait_until_ms: Some(100),
        created_ms: 6,
        ..report
    };
    registry.post_message(&question).unwrap();

    assert!(!registry.take_agent_slot(first.run.id, 100).unwrap());
    assert!(registry.take_agent_slot(first.run.id, 7).unwrap());
    assert_eq!(
        registry.agent_run(first.run.id).unwrap().result.diagnostic,
        None
    );
}

/// A dropped, answered, or read question behind a slot-waiting prompt no
/// longer lets that prompt bypass the agent slot limit.
#[test]
fn a_settled_question_behind_a_slot_waiting_prompt_still_waits_for_a_slot() {
    use crate::agent_execution::mailbox::{Message, Party, Receipt, State as Mail};
    use crate::model::MessageId;

    let (mut registry, _directory, mut request) = fixture();
    registry.use_concurrency(concurrency::Setting::fixed(1));
    let (asked, source) = agent_in_a_turn(&mut registry, &request);
    let run = registry.agent_run(asked.run.id).unwrap();
    registry
        .update_agent_run(
            run.id,
            run.revision,
            Update::Finished {
                state: State::Succeeded,
                result: Default::default(),
            },
            2,
        )
        .unwrap();
    request.idempotency_key = "asker".into();
    registry.submit_agent(&Origin::User, &request, 3).unwrap();

    let first = registry
        .submit_agent_with_spec(
            &Origin::User,
            &follow_up(asked.agent.id, "first"),
            Selection {
                waits_for_slot: true,
                ..Default::default()
            },
            None,
            4,
        )
        .unwrap();
    let lineage = crate::agent_execution::Lineage(source.id());
    let make_question = |body: &str, created_ms: u64| Message {
        id: MessageId::new(),
        from: Party::user(),
        to: Party {
            lineage: Some(lineage),
            session: Some(source.id()),
            title: None,
            device: None,
        },
        reply_to: None,
        body: body.into(),
        wait_until_ms: Some(100),
        state: Mail::Pending,
        created_ms,
    };
    let reply_to = |question: &Message, created_ms: u64| Message {
        id: MessageId::new(),
        from: Party {
            lineage: Some(lineage),
            session: Some(source.id()),
            title: None,
            device: None,
        },
        to: Party::user(),
        reply_to: Some(question.id),
        body: "Option A".into(),
        wait_until_ms: None,
        state: Mail::Pending,
        created_ms,
    };

    // 1. A question whose queued run was dropped does not bypass the limit.
    let dropped_q = make_question("Dropped?", 5);
    registry.post_message(&dropped_q).unwrap();
    let MessageHandoff::Accepted(dropped_run) =
        hand_message(&mut registry, &asked.agent, &source, &dropped_q, 5)
    else {
        panic!("expected queued run for dropped question");
    };
    assert!(
        registry
            .drop_waiting_run(
                asked.agent.id,
                dropped_run.run.id,
                false,
                "Removed",
                "helper",
                None,
                Some(source.id()),
                6,
            )
            .unwrap()
            .is_some()
    );
    assert!(!registry.take_agent_slot(first.run.id, 7).unwrap());

    // 2. A delivered question that already has an answer does not bypass.
    let answered_run_q = make_question("Answered run?", 8);
    registry.post_message(&answered_run_q).unwrap();
    let MessageHandoff::Accepted(_) =
        hand_message(&mut registry, &asked.agent, &source, &answered_run_q, 8)
    else {
        panic!("expected queued run for answered question");
    };
    registry
        .post_message(&reply_to(&answered_run_q, 9))
        .unwrap();
    assert!(!registry.take_agent_slot(first.run.id, 10).unwrap());

    // 3. A pending question that already has an answer does not bypass.
    let answered_pending_q = make_question("Answered pending?", 11);
    registry.post_message(&answered_pending_q).unwrap();
    registry
        .post_message(&reply_to(&answered_pending_q, 12))
        .unwrap();
    assert!(!registry.take_agent_slot(first.run.id, 13).unwrap());

    // 4. A pending question that was already read does not bypass.
    let read_pending_q = make_question("Already read?", 14);
    registry.post_message(&read_pending_q).unwrap();
    registry
        .acknowledge_messages(
            Some(lineage),
            Some(source.id()),
            &Receipt {
                ids: vec![read_pending_q.id],
            },
            15,
        )
        .unwrap();
    assert!(!registry.take_agent_slot(first.run.id, 16).unwrap());
}

/// `count` agents of one caller, each cut off in the process `session` makes.
fn cut_off_agents(
    registry: &mut Registry,
    request: &Submit,
    count: usize,
    session: impl Fn() -> HostedSession,
) -> Vec<Accepted> {
    let agents: Vec<_> = (0..count)
        .map(|index| {
            let request = Submit {
                idempotency_key: format!("cut-off-{index}"),
                ..request.clone()
            };
            let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
            assert!(registry.claim_agent_dispatch(&accepted, 2).unwrap());
            registry
                .bind_agent(accepted.agent.id, None, session())
                .unwrap();
            accepted
        })
        .collect();
    registry.interrupt_unproven_agent_runs(3).unwrap();
    for agent in &agents {
        assert_eq!(
            registry.agent_run(agent.run.id).unwrap().state,
            State::Interrupted
        );
    }
    agents
}

/// Agents cut off before the computer last started left no process, so they
/// keep no slot from a new one. Nothing is sent to them again until their
/// owner says so, and that takes a slot like any other run.
#[test]
fn agents_cut_off_before_a_restart_of_the_computer_hold_no_slot() {
    let (mut registry, _directory, mut request) = fixture();
    registry.use_concurrency(concurrency::Setting::fixed(20));
    let cut_off = cut_off_agents(&mut registry, &request, 20, source);

    request.idempotency_key = "after-restart".into();
    let first = registry.submit_agent(&Origin::User, &request, 10).unwrap();
    assert!(first.created);
    for agent in &cut_off {
        let id = agent.agent.id;
        assert!(registry.agent_has_unverified_run(id).unwrap());
        let refused = registry
            .submit_agent(&Origin::User, &follow_up(id, &format!("plain-{id}")), 11)
            .unwrap_err()
            .to_string();
        assert!(refused.contains(&agent.run.id.to_string()), "{refused}");
    }

    let go_on = |registry: &mut Registry, cut: &Accepted| {
        registry.submit_agent_with_spec(
            &Origin::User,
            &follow_up(cut.agent.id, &format!("go-on-{}", cut.agent.id)),
            Selection::default(),
            Some(cut.run.id),
            12,
        )
    };
    for cut in &cut_off[..19] {
        go_on(&mut registry, cut).unwrap();
    }
    let AcceptanceError::LimitReached(refusal) = go_on(&mut registry, &cut_off[19]).unwrap_err()
    else {
        panic!("continuing one that holds no slot goes past the limit");
    };
    assert_eq!((refusal.running, refusal.limit), (20, 20));
    finish_capacity_run(&mut registry, &first);
    go_on(&mut registry, &cut_off[19]).unwrap();
}

/// A run cut off since the computer started may still have its process. It
/// keeps its slot until that process is proved to have stopped, and doesn't
/// take one again when the conversation runs again.
#[test]
fn a_cut_off_run_keeps_its_slot_until_its_process_is_gone() {
    for in_another in [true, false] {
        let (mut registry, _directory, mut request) = fixture();
        registry.use_concurrency(concurrency::Setting::fixed(1));
        let cut_off = cut_off_agents(&mut registry, &request, 1, source_since_boot);
        let id = cut_off[0].agent.id;
        request.idempotency_key = "another".into();
        let AcceptanceError::LimitReached(refusal) = registry
            .submit_agent(&Origin::User, &request, 10)
            .unwrap_err()
        else {
            panic!("its process may still run");
        };
        assert_eq!(refusal.holders[0].run, cut_off[0].run.id);

        let previous = registry.agent(id).unwrap().session.unwrap();
        assert!(registry.stop_agent_process(&previous, 11).unwrap());
        let another = registry.submit_agent(&Origin::User, &request, 12).unwrap();
        finish_capacity_run(&mut registry, &another);

        let HostedSession::Chat(previous) = previous else {
            unreachable!()
        };
        if in_another {
            let mut successor = previous.clone();
            successor.proof.as_mut().unwrap().host_incarnation =
                crate::model::HostIncarnation::new("reopened");
            assert!(
                registry
                    .adopt_successor(&previous, &successor, None)
                    .unwrap()
            );
        } else {
            assert!(registry.agent_process_runs_again(id, &previous).unwrap());
        }
        assert!(!registry.agent_process_ended(id).unwrap());
        assert!(registry.agent_has_unverified_run(id).unwrap());
        request.idempotency_key = "after-reopening".into();
        assert!(
            registry
                .submit_agent(&Origin::User, &request, 40)
                .unwrap()
                .created
        );
    }
}

/// Terminal continuities with an observed end (`Exited`, `RelaunchAvailable`
/// with `last_exit: Some(_)`, and `Failed`) hold no interrupted concurrency
/// slot even in the same kernel boot; `RelaunchAvailable { last_exit: None }`
/// carries neither exit proof nor boot ID and fails closed, while `Live` and
/// `DetachedSameBoot` hold a slot until reboot.
#[test]
fn non_live_terminal_continuities_hold_no_interrupted_slot_while_live_ones_do() {
    use crate::model::{
        BootId, HostIncarnation, HostSessionId, LaunchRecipe, RuntimeError, TerminalContinuity,
        TerminalExit, TerminalId, TerminalSession,
    };

    let current_boot = crate::model::current_boot_id().unwrap();
    let earlier_boot = BootId::new("earlier-boot");
    assert_ne!(current_boot, earlier_boot);

    let recipe = || LaunchRecipe {
        program: "claude".into(),
        arguments: Vec::new(),
        working_directory: "/fixture".into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let terminal_session = |continuity| TerminalSession {
        id: TerminalId::new(),
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        launch: recipe(),
        transcript_path: None,
        resume_hint: None,
        continuity,
    };
    let terminal = |continuity| HostedSession::Terminal(terminal_session(continuity));

    let (mut registry, _directory, mut request) = fixture();
    registry.use_concurrency(concurrency::Setting::fixed(1));

    let proved_ended = [
        TerminalContinuity::Exited {
            last_exit: TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 1,
            },
        },
        TerminalContinuity::RelaunchAvailable {
            recipe: recipe(),
            last_exit: Some(TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 2,
            }),
        },
        TerminalContinuity::Failed {
            typed_error: RuntimeError {
                code: "spawn_failed".into(),
                message: "failed to spawn".into(),
            },
            retryable: true,
        },
    ];
    for (index, continuity) in proved_ended.into_iter().enumerate() {
        let session = terminal_session(continuity);
        assert!(terminal_session_gone(&session, None));
        assert!(terminal_session_gone(&session, Some(&current_boot)));

        request.idempotency_key = format!("non-live-{index}");
        let accepted = registry.submit_agent(&Origin::User, &request, 10).unwrap();
        assert!(registry.claim_agent_dispatch(&accepted, 11).unwrap());
        registry
            .bind_agent(accepted.agent.id, None, HostedSession::Terminal(session))
            .unwrap();
        registry.interrupt_unproven_agent_runs(12).unwrap();
        assert!(
            registry
                .agent_has_unverified_run(accepted.agent.id)
                .unwrap()
        );

        request.idempotency_key = format!("probe-after-non-live-{index}");
        let next = registry.submit_agent(&Origin::User, &request, 13).unwrap();
        assert!(next.created);
        finish_capacity_run(&mut registry, &next);
    }

    // `RelaunchAvailable { last_exit: None }` has neither exit proof nor boot
    // ID and must fail closed both with and without a current boot ID.
    {
        let unconfirmed = terminal_session(TerminalContinuity::RelaunchAvailable {
            recipe: recipe(),
            last_exit: None,
        });
        assert!(!terminal_session_gone(&unconfirmed, None));
        assert!(!terminal_session_gone(&unconfirmed, Some(&current_boot)));

        let (mut registry, _directory, mut request) = fixture();
        registry.use_concurrency(concurrency::Setting::fixed(1));
        request.idempotency_key = "relaunch-without-exit".into();
        let accepted = registry.submit_agent(&Origin::User, &request, 15).unwrap();
        assert!(registry.claim_agent_dispatch(&accepted, 16).unwrap());
        registry
            .bind_agent(
                accepted.agent.id,
                None,
                HostedSession::Terminal(unconfirmed),
            )
            .unwrap();
        registry.interrupt_unproven_agent_runs(17).unwrap();

        request.idempotency_key = "blocked-by-relaunch-without-exit".into();
        let AcceptanceError::LimitReached(refusal) = registry
            .submit_agent(&Origin::User, &request, 18)
            .unwrap_err()
        else {
            panic!("RelaunchAvailable without last_exit must keep its slot");
        };
        assert_eq!(refusal.holders[0].run, accepted.run.id);
    }

    let live_variants = |boot_id: BootId| {
        [
            TerminalContinuity::Live {
                host_session_id: HostSessionId::new("host"),
                boot_id: boot_id.clone(),
                host_incarnation: HostIncarnation::new("inc-1"),
            },
            TerminalContinuity::DetachedSameBoot {
                host_session_id: HostSessionId::new("host"),
                boot_id,
                host_incarnation: HostIncarnation::new("inc-1"),
            },
        ]
    };
    for (index, continuity) in live_variants(current_boot).into_iter().enumerate() {
        let (mut registry, _directory, mut request) = fixture();
        registry.use_concurrency(concurrency::Setting::fixed(1));
        request.idempotency_key = format!("same-boot-live-{index}");
        let accepted = registry.submit_agent(&Origin::User, &request, 20).unwrap();
        assert!(registry.claim_agent_dispatch(&accepted, 21).unwrap());
        registry
            .bind_agent(accepted.agent.id, None, terminal(continuity))
            .unwrap();
        registry.interrupt_unproven_agent_runs(22).unwrap();

        request.idempotency_key = format!("blocked-by-live-{index}");
        let AcceptanceError::LimitReached(refusal) = registry
            .submit_agent(&Origin::User, &request, 23)
            .unwrap_err()
        else {
            panic!("same-boot live/detached terminal must hold its slot");
        };
        assert_eq!(refusal.holders[0].run, accepted.run.id);
    }

    for (index, continuity) in live_variants(earlier_boot).into_iter().enumerate() {
        let (mut registry, _directory, mut request) = fixture();
        registry.use_concurrency(concurrency::Setting::fixed(1));
        request.idempotency_key = format!("earlier-boot-live-{index}");
        let accepted = registry.submit_agent(&Origin::User, &request, 30).unwrap();
        assert!(registry.claim_agent_dispatch(&accepted, 31).unwrap());
        registry
            .bind_agent(accepted.agent.id, None, terminal(continuity))
            .unwrap();
        registry.interrupt_unproven_agent_runs(32).unwrap();

        request.idempotency_key = format!("freed-after-reboot-{index}");
        let next = registry.submit_agent(&Origin::User, &request, 33).unwrap();
        assert!(next.created);
        finish_capacity_run(&mut registry, &next);
    }
}

/// An earlier-boot chat whose paired terminal, attached console, or owned
/// Codex listener still belongs to the current boot (or carries an incomplete
/// allocator proof) must keep its interrupted slot; once those are exited or
/// from an earlier boot, the slot is freed.
#[test]
fn cross_boot_chat_with_same_boot_terminal_console_or_codex_listener_keeps_slot() {
    use crate::chat::OwnedCodexListener;
    use crate::model::{
        BootId, HostIncarnation, HostSessionId, HostSessionProof, LaunchRecipe, TerminalContinuity,
        TerminalExit, TerminalId, TerminalSession,
    };

    let current_boot = crate::model::current_boot_id().unwrap();
    let earlier_boot = BootId::new("boot");
    assert_ne!(current_boot, earlier_boot);

    let make_recipe = || LaunchRecipe {
        program: "claude".into(),
        arguments: Vec::new(),
        working_directory: "/fixture".into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let make_terminal = |id: TerminalId, continuity: TerminalContinuity| TerminalSession {
        id,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        launch: make_recipe(),
        transcript_path: None,
        resume_hint: None,
        continuity,
    };
    let relaunch_without_exit = || TerminalContinuity::RelaunchAvailable {
        recipe: make_recipe(),
        last_exit: None,
    };
    let live_in_current = TerminalContinuity::Live {
        host_session_id: HostSessionId::new("host"),
        boot_id: current_boot.clone(),
        host_incarnation: HostIncarnation::new("cur"),
    };
    let exited = TerminalContinuity::Exited {
        last_exit: TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 1,
        },
    };
    let current_proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: current_boot,
        host_incarnation: HostIncarnation::new("cur"),
    };
    let incomplete_proof = HostSessionProof {
        host_session_id: HostSessionId::new(""),
        boot_id: earlier_boot.clone(),
        host_incarnation: HostIncarnation::new("old"),
    };
    let earlier_proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: earlier_boot,
        host_incarnation: HostIncarnation::new("old"),
    };

    // 1. Earlier-boot chat with live same-boot paired terminal keeps slot.
    {
        let (mut registry, _directory, mut request) = fixture();
        registry.use_concurrency(concurrency::Setting::fixed(1));
        let HostedSession::Chat(mut chat) = source() else {
            unreachable!()
        };
        chat.terminal = Some(Box::new(make_terminal(
            TerminalId::new(),
            live_in_current.clone(),
        )));
        let cut = cut_off_agents(&mut registry, &request, 1, || {
            HostedSession::Chat(chat.clone())
        });
        request.idempotency_key = "probe-paired-live".into();
        let AcceptanceError::LimitReached(refusal) = registry
            .submit_agent(&Origin::User, &request, 10)
            .unwrap_err()
        else {
            panic!("same-boot live paired terminal must keep the slot");
        };
        assert_eq!(refusal.holders[0].run, cut[0].run.id);
    }

    // 2. Earlier-boot chat with exited paired terminal frees slot.
    {
        let (mut registry, _directory, mut request) = fixture();
        registry.use_concurrency(concurrency::Setting::fixed(1));
        let HostedSession::Chat(mut chat) = source() else {
            unreachable!()
        };
        chat.terminal = Some(Box::new(make_terminal(TerminalId::new(), exited)));
        let _ = cut_off_agents(&mut registry, &request, 1, || {
            HostedSession::Chat(chat.clone())
        });
        request.idempotency_key = "probe-paired-exited".into();
        assert!(
            registry
                .submit_agent(&Origin::User, &request, 10)
                .unwrap()
                .created
        );
    }

    // 2b. Earlier-boot chat with embedded `RelaunchAvailable { last_exit: None }`
    // paired terminal frees slot after reboot (its enclosing chat carries the
    // earlier-boot proof).
    {
        let (mut registry, _directory, mut request) = fixture();
        registry.use_concurrency(concurrency::Setting::fixed(1));
        let HostedSession::Chat(mut chat) = source() else {
            unreachable!()
        };
        chat.terminal = Some(Box::new(make_terminal(
            TerminalId::new(),
            relaunch_without_exit(),
        )));
        let _ = cut_off_agents(&mut registry, &request, 1, || {
            HostedSession::Chat(chat.clone())
        });
        request.idempotency_key = "probe-paired-relaunch-without-exit".into();
        assert!(
            registry
                .submit_agent(&Origin::User, &request, 10)
                .unwrap()
                .created
        );
    }

    // 3. Earlier-boot chat with live same-boot agent console keeps slot.
    {
        let (mut registry, _directory, mut request) = fixture();
        registry.use_concurrency(concurrency::Setting::fixed(1));
        let hosted = source();
        let console = make_terminal(hosted.id(), live_in_current);
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        assert!(registry.claim_agent_dispatch(&accepted, 2).unwrap());
        registry
            .bind_agent(accepted.agent.id, None, hosted.clone())
            .unwrap();
        registry
            .bind_agent_console(accepted.agent.id, &hosted, console)
            .unwrap();
        registry.interrupt_unproven_agent_runs(3).unwrap();

        request.idempotency_key = "probe-console-live".into();
        let AcceptanceError::LimitReached(refusal) = registry
            .submit_agent(&Origin::User, &request, 10)
            .unwrap_err()
        else {
            panic!("same-boot live console must keep the slot");
        };
        assert_eq!(refusal.holders[0].run, accepted.run.id);
    }

    // 3b. Earlier-boot chat with `agent.console` in `RelaunchAvailable { last_exit: None }`
    // keeps slot (console is independent of chat's boot proof and fails closed).
    {
        let (mut registry, _directory, mut request) = fixture();
        registry.use_concurrency(concurrency::Setting::fixed(1));
        let hosted = source();
        let console = make_terminal(hosted.id(), relaunch_without_exit());
        let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
        assert!(registry.claim_agent_dispatch(&accepted, 2).unwrap());
        registry
            .bind_agent(accepted.agent.id, None, hosted.clone())
            .unwrap();
        registry
            .bind_agent_console(accepted.agent.id, &hosted, console)
            .unwrap();
        registry.interrupt_unproven_agent_runs(3).unwrap();

        request.idempotency_key = "probe-console-relaunch-without-exit".into();
        let AcceptanceError::LimitReached(refusal) = registry
            .submit_agent(&Origin::User, &request, 10)
            .unwrap_err()
        else {
            panic!("agent.console in RelaunchAvailable without last_exit must keep the slot");
        };
        assert_eq!(refusal.holders[0].run, accepted.run.id);
    }

    // 4. Earlier-boot chat with same-boot or incomplete Codex listener keeps
    // slot; earlier-boot Codex listener frees it.
    for (index, (allocator, should_hold)) in [
        (current_proof, true),
        (incomplete_proof, true),
        (earlier_proof, false),
    ]
    .into_iter()
    .enumerate()
    {
        let (mut registry, _directory, mut request) = fixture();
        registry.use_concurrency(concurrency::Setting::fixed(1));
        let HostedSession::Chat(mut chat) = source() else {
            unreachable!()
        };
        chat.owned_codex_listener = Some(OwnedCodexListener {
            socket: "/tmp/codex.sock".into(),
            allocator,
        });
        let cut = cut_off_agents(&mut registry, &request, 1, || {
            HostedSession::Chat(chat.clone())
        });
        request.idempotency_key = format!("probe-listener-{index}");
        let result = registry.submit_agent(&Origin::User, &request, 10);
        if should_hold {
            let AcceptanceError::LimitReached(refusal) = result.unwrap_err() else {
                panic!("same-boot or incomplete Codex listener must keep the slot");
            };
            assert_eq!(refusal.holders[0].run, cut[0].run.id);
        } else {
            assert!(result.unwrap().created);
        }
    }
}

/// A provider that exits mid-turn (leaving an interrupted run) or is later
/// noted gone via `note_interrupted_process_gone` frees its concurrency slot
/// in the same boot without recording full attachment teardown (`process_end`),
/// while keeping the interrupted record, queued follow-ups, and continuation
/// semantics intact. A live provider whose run was interrupted keeps its slot
/// until its exact process is confirmed gone.
#[test]
fn mid_turn_provider_exit_and_note_interrupted_process_gone_free_same_boot_slots() {
    let chat_in_current = || {
        let HostedSession::Chat(chat) = source_since_boot() else {
            unreachable!()
        };
        chat
    };

    let (mut registry, _directory, mut request) = fixture();
    registry.use_concurrency(concurrency::Setting::fixed(1));

    // 1. Mid-turn direct provider exit (`provider_ended = true`) frees the
    // slot atomically while keeping `process_end` unset and queued runs intact.
    request.idempotency_key = "mid-turn-exit".into();
    let exited = registry.submit_agent(&Origin::User, &request, 10).unwrap();
    let queued = registry
        .submit_agent(
            &Origin::User,
            &follow_up(exited.agent.id, "queued-behind-exit"),
            11,
        )
        .unwrap();
    assert!(registry.claim_agent_dispatch(&exited, 12).unwrap());
    let exited_chat = chat_in_current();
    registry
        .bind_agent(
            exited.agent.id,
            None,
            HostedSession::Chat(exited_chat.clone()),
        )
        .unwrap();
    assert_eq!(
        registry
            .record_native_agent_run_with_provider_end(
                &exited_chat,
                exited.run.id,
                &Update::Started {
                    provider_key: "turn-1".into(),
                },
                13,
                false,
                None,
            )
            .unwrap(),
        (true, false)
    );
    assert_eq!(
        registry
            .record_native_agent_run_with_provider_end(
                &exited_chat,
                exited.run.id,
                &Update::Finished {
                    state: State::Interrupted,
                    result: crate::agent_execution::ResultSummary {
                        diagnostic: Some(
                            "The provider exited before reporting this prompt's final result"
                                .into(),
                        ),
                        ..Default::default()
                    },
                },
                14,
                true,
                None,
            )
            .unwrap(),
        (true, true)
    );
    assert!(!registry.agent_process_ended(exited.agent.id).unwrap());
    assert!(registry.agent_has_unverified_run(exited.agent.id).unwrap());
    assert_eq!(
        registry.agent_run(queued.run.id).unwrap().state,
        State::Accepted
    );

    // Another caller immediately gets the freed slot; continuing the exited
    // interrupted agent while full is refused and leaves its queue untouched.
    request.idempotency_key = "taker".into();
    let taker = registry.submit_agent(&Origin::User, &request, 15).unwrap();
    assert!(taker.created);
    let continue_exited = follow_up(exited.agent.id, "go-on-after-exit");
    assert!(matches!(
        registry.submit_agent_with_spec(
            &Origin::User,
            &continue_exited,
            Selection::default(),
            Some(exited.run.id),
            16,
        ),
        Err(AcceptanceError::LimitReached(_))
    ));
    assert_eq!(
        registry.agent_run(queued.run.id).unwrap().state,
        State::Accepted
    );

    finish_capacity_run(&mut registry, &taker);
    let continued = registry
        .submit_agent_with_spec(
            &Origin::User,
            &continue_exited,
            Selection::default(),
            Some(exited.run.id),
            17,
        )
        .unwrap();
    assert!(continued.created);
    assert_eq!(
        registry.agent_run(queued.run.id).unwrap().state,
        State::Failed
    );
    finish_capacity_run(&mut registry, &continued);

    // 2. Interruption while provider still runs (`provider_ended = false`)
    // keeps the slot until `note_interrupted_process_gone` records the exact
    // process exit; mismatched proofs and repeat calls are no-ops.
    request.idempotency_key = "live-interrupted".into();
    let live = registry.submit_agent(&Origin::User, &request, 20).unwrap();
    assert!(registry.claim_agent_dispatch(&live, 21).unwrap());
    let live_chat = chat_in_current();
    registry
        .bind_agent(live.agent.id, None, HostedSession::Chat(live_chat.clone()))
        .unwrap();
    assert_eq!(
        registry
            .record_native_agent_run_with_provider_end(
                &live_chat,
                live.run.id,
                &Update::Started {
                    provider_key: "turn-2".into(),
                },
                22,
                false,
                None,
            )
            .unwrap(),
        (true, false)
    );
    assert_eq!(
        registry
            .record_native_agent_run_with_provider_end(
                &live_chat,
                live.run.id,
                &Update::Finished {
                    state: State::Interrupted,
                    result: crate::agent_execution::ResultSummary {
                        diagnostic: Some("Turn interrupted while provider still runs".into()),
                        ..Default::default()
                    },
                },
                23,
                false,
                None,
            )
            .unwrap(),
        (true, false)
    );
    request.idempotency_key = "blocked-while-live".into();
    let AcceptanceError::LimitReached(refusal) = registry
        .submit_agent(&Origin::User, &request, 24)
        .unwrap_err()
    else {
        panic!("interrupted run with live provider must keep its slot");
    };
    assert_eq!(refusal.holders[0].run, live.run.id);

    let mut wrong_chat = live_chat.clone();
    wrong_chat.proof.as_mut().unwrap().host_incarnation =
        crate::model::HostIncarnation::new("other-incarnation");
    assert!(
        !registry
            .note_interrupted_process_gone(&HostedSession::Chat(wrong_chat))
            .unwrap()
    );
    assert!(matches!(
        registry.submit_agent(&Origin::User, &request, 25),
        Err(AcceptanceError::LimitReached(_))
    ));

    assert!(
        registry
            .note_interrupted_process_gone(&HostedSession::Chat(live_chat.clone()))
            .unwrap()
    );
    assert!(
        !registry
            .note_interrupted_process_gone(&HostedSession::Chat(live_chat))
            .unwrap(),
        "second call must be an idempotent no-op"
    );
    assert!(!registry.agent_process_ended(live.agent.id).unwrap());
    assert!(registry.agent_has_unverified_run(live.agent.id).unwrap());
    assert!(
        registry
            .submit_agent(&Origin::User, &request, 26)
            .unwrap()
            .created
    );
}

#[test]
fn the_run_limit_spans_user_child_and_automation_origins() {
    let (mut registry, _directory, mut request) = fixture();
    let origins = [
        registry.execution_origin(&Authority::default()).unwrap(),
        capacity_child_origin(&mut registry),
        capacity_child_origin(&mut registry),
        Origin::Automation {
            id: uuid::Uuid::new_v4(),
        },
    ];
    let mut first = None;
    for (scope, origin) in origins.iter().enumerate() {
        for index in 0..concurrency::DEFAULT_TOTAL / origins.len() {
            request.idempotency_key = format!("global-{scope}-{index}");
            let accepted = registry.submit_agent(origin, &request, 10).unwrap();
            if first.is_none() {
                first = Some(accepted);
            }
        }
    }
    assert_eq!(
        registry.agents(None).unwrap().len(),
        concurrency::DEFAULT_TOTAL
    );
    let other = Origin::Automation {
        id: uuid::Uuid::new_v4(),
    };
    let before = registry.model().unwrap();
    request.idempotency_key = "global-over-limit".into();
    let AcceptanceError::LimitReached(refusal) =
        registry.submit_agent(&other, &request, 20).unwrap_err()
    else {
        panic!("the 33rd run is refused");
    };
    assert_eq!(refusal.running, concurrency::DEFAULT_TOTAL);
    assert_eq!(refusal.limit, concurrency::DEFAULT_TOTAL);
    // The other callers' runs are counted, not named.
    assert_eq!(refusal.yours, 0);
    assert!(refusal.holders.is_empty());
    assert_eq!(registry.model().unwrap(), before);
    finish_capacity_run(&mut registry, &first.unwrap());
    assert!(registry.submit_agent(&other, &request, 40).unwrap().created);
    // Completed conversation remains open alongside the 32 owned runs.
    assert_eq!(
        registry.agents(None).unwrap().len(),
        concurrency::DEFAULT_TOTAL + 1
    );
}

/// An agent whose run was interrupted stands at that run, though a
/// prompt queued behind it is later: the agent waits for an acknowledgment. This is what
/// `agent close --interrupted` looks for.
#[test]
fn an_interrupted_run_is_where_its_agent_stands_despite_a_later_queued_run() {
    let (mut registry, _directory, request) = fixture();
    let head = registry.submit_agent(&Origin::User, &request, 10).unwrap();
    let follow_up = Submit {
        name: None,
        destination: Destination::Existing(head.agent.id),
        prompt: "after".into(),
        idempotency_key: "queued-behind".into(),
    };
    let queued = registry
        .submit_agent(&Origin::User, &follow_up, 11)
        .unwrap();
    assert_eq!(
        registry.standing_agent_run(head.agent.id).unwrap().id,
        queued.run.id
    );
    registry
        .update_agent_run(
            head.run.id,
            1,
            Update::Finished {
                state: State::Interrupted,
                result: Default::default(),
            },
            12,
        )
        .unwrap();
    assert_eq!(
        registry.latest_agent_run(head.agent.id).unwrap().id,
        queued.run.id
    );
    let standing = registry.standing_agent_run(head.agent.id).unwrap();
    assert_eq!(
        (standing.id, standing.state),
        (head.run.id, State::Interrupted)
    );
    assert!(registry.agent_has_unverified_run(head.agent.id).unwrap());
}

/// A run an update stopped after its dispatcher claimed it, but before
/// its provider started it, goes back to its place in the queue at
/// whichever daemon serves next, unsent and without acknowledgment, and
/// its queue stays queued behind it.
#[test]
fn a_run_an_update_stopped_before_it_started_goes_back_to_its_queue() {
    let (mut registry, _directory, spawn) = fixture();
    let head = registry.submit_agent(&Origin::User, &spawn, 10).unwrap();
    let agent = head.agent.id;
    let queued = registry
        .submit_agent(&Origin::User, &follow_up(agent, "behind"), 11)
        .unwrap();
    // Nothing was sent yet, so the update holds it like the rest.
    assert_eq!(registry.mark_update_suspension(agent, 11).unwrap(), None);
    assert!(registry.claim_agent_dispatch(&head, 12).unwrap());
    for _ in 0..2 {
        assert_eq!(
            registry.mark_update_suspension(agent, 13).unwrap(),
            Some(head.run.id)
        );
    }
    // The other unexplained loss still needs someone to look.
    let (mut other, _other_directory, other_spawn) = fixture();
    let lost = other.submit_agent(&Origin::User, &other_spawn, 10).unwrap();
    assert!(other.claim_agent_dispatch(&lost, 12).unwrap());
    other.interrupt_unproven_agent_runs(14).unwrap();
    assert_eq!(
        other.agent_run(lost.run.id).unwrap().state,
        State::Interrupted
    );
    assert!(other.agent_has_unverified_run(lost.agent.id).unwrap());

    registry.interrupt_unproven_agent_runs(14).unwrap();
    let requeued = registry.agent_run(head.run.id).unwrap();
    assert_eq!(requeued.state, State::Accepted);
    assert_eq!(requeued.result.diagnostic, None);
    assert!(registry.agent_run_is_queued(head.run.id).unwrap());
    // It is sent as itself, not to carry on a turn it never had.
    assert!(!resumes_after_update(&registry.db, head.run.id).unwrap());
    assert!(!registry.agent_has_unverified_run(agent).unwrap());
    assert!(registry.agent_run_is_queued(queued.run.id).unwrap());
    assert_eq!(
        registry.run_ahead_of(queued.run.id).unwrap(),
        Some(head.run.id)
    );
    assert_eq!(update_suspension(&registry.db, head.run.id).unwrap(), None);
    // A later daemon finds it as any queued run.
    registry.interrupt_unproven_agent_runs(15).unwrap();
    assert_eq!(registry.agent_run(head.run.id).unwrap(), requeued);
}

/// A run an update stopped before its provider reported starting it,
/// in a conversation whose retained helper may have taken its prompt,
/// goes back to its queue only when the next daemon adopted that helper,
/// which then owns it if it took it. One whose helper the next daemon
/// could not adopt ends unconfirmed instead of going twice, and the
/// queue behind it goes on.
#[test]
fn a_run_whose_retained_helper_was_not_adopted_is_not_sent_again() {
    for adopted in [false, true] {
        let (mut registry, _directory, spawn) = fixture();
        let head = registry.submit_agent(&Origin::User, &spawn, 10).unwrap();
        let agent = head.agent.id;
        let queued = registry
            .submit_agent(&Origin::User, &follow_up(agent, "behind"), 11)
            .unwrap();
        let mut retained = source();
        let HostedSession::Chat(chat) = &mut retained else {
            unreachable!()
        };
        chat.native_continuity = crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
        assert!(chat.has_valid_native_continuity());
        assert!(registry.claim_agent_dispatch(&head, 12).unwrap());
        registry.bind_agent(agent, None, retained.clone()).unwrap();
        assert_eq!(
            registry.mark_update_suspension(agent, 13).unwrap(),
            Some(head.run.id)
        );

        // The adopted helper owns no run: it never took the prompt.
        let adoption = Retained {
            runs: Vec::new(),
            actors: if adopted { vec![retained] } else { Vec::new() },
            ..Retained::default()
        };
        registry
            .interrupt_unproven_agent_runs_except(14, &adoption)
            .unwrap();
        let run = registry.agent_run(head.run.id).unwrap();
        if adopted {
            assert_eq!(run.state, State::Accepted, "{run:?}");
            assert!(registry.agent_run_is_queued(head.run.id).unwrap());
            assert_eq!(
                registry.run_ahead_of(queued.run.id).unwrap(),
                Some(head.run.id)
            );
        } else {
            assert_eq!(run.state, State::Cancelled, "{run:?}");
            assert_eq!(
                run.result.diagnostic.as_deref(),
                Some(STOPPED_FOR_UPDATE_UNCONFIRMED)
            );
            assert!(!registry.agent_run_is_queued(head.run.id).unwrap());
            assert_eq!(registry.run_ahead_of(queued.run.id).unwrap(), None);
        }
        assert!(registry.agent_run_is_queued(queued.run.id).unwrap());
        assert!(!registry.agent_has_unverified_run(agent).unwrap());
    }
}

/// Its owner interrupted the agent, and with it a run an update stopped
/// before its provider started it, before the daemon was lost. The next
/// daemon does not send that run: it ends stopped, and the queue goes on.
#[test]
fn a_run_its_owner_interrupted_before_the_daemon_was_lost_stays_stopped() {
    let (mut registry, _directory, spawn) = fixture();
    let head = registry.submit_agent(&Origin::User, &spawn, 10).unwrap();
    let agent = head.agent.id;
    let queued = registry
        .submit_agent(&Origin::User, &follow_up(agent, "behind"), 11)
        .unwrap();
    assert!(registry.claim_agent_dispatch(&head, 12).unwrap());
    assert_eq!(
        registry.mark_update_suspension(agent, 13).unwrap(),
        Some(head.run.id)
    );
    assert!(
        registry
            .forgo_update_continuations(agent, 14)
            .unwrap()
            .stopping
    );

    registry.interrupt_unproven_agent_runs(15).unwrap();
    let stopped = registry.agent_run(head.run.id).unwrap();
    assert_eq!(stopped.state, State::Cancelled, "{stopped:?}");
    assert!(!registry.agent_run_is_queued(head.run.id).unwrap());
    assert!(!registry.agent_has_unverified_run(agent).unwrap());
    assert!(registry.agent_run_is_queued(queued.run.id).unwrap());
    assert_eq!(registry.run_ahead_of(queued.run.id).unwrap(), None);
}

/// The provider's own report that the turn stopped says the update did
/// it; a refused stop leaves the run as any other.
#[test]
fn an_update_suspension_explains_the_reported_stop_and_ends_with_its_run() {
    let (mut registry, _directory, spawn) = fixture();
    let head = registry.submit_agent(&Origin::User, &spawn, 10).unwrap();
    let agent = head.agent.id;
    assert!(registry.claim_agent_dispatch(&head, 11).unwrap());
    let claimed = registry.agent_run(head.run.id).unwrap();
    let started = registry
        .update_agent_run(
            head.run.id,
            claimed.revision,
            Update::Started {
                provider_key: "turn".into(),
            },
            12,
        )
        .unwrap();
    assert_eq!(
        registry.mark_update_suspension(agent, 13).unwrap(),
        Some(head.run.id)
    );
    registry.clear_update_suspension(head.run.id).unwrap();
    assert_eq!(update_suspension(&registry.db, head.run.id).unwrap(), None);
    registry.mark_update_suspension(agent, 14).unwrap();
    let stopped = registry
        .update_agent_run(
            head.run.id,
            started.revision,
            Update::Finished {
                state: State::Cancelled,
                result: ResultSummary::default(),
            },
            15,
        )
        .unwrap();
    assert_eq!(
        stopped.result.diagnostic.as_deref(),
        Some(STOPPED_FOR_UPDATE)
    );
    assert_eq!(update_suspension(&registry.db, head.run.id).unwrap(), None);
}

/// A turn the update carries to the next daemon with no way to record
/// its end settles there without blocking the queue; a source that
/// refuses to prepare withdraws the mark and the run stays as any other.
#[test]
fn a_run_an_update_carried_settles_without_blocking_its_queue() {
    let (mut registry, _directory, spawn) = fixture();
    let head = registry.submit_agent(&Origin::User, &spawn, 10).unwrap();
    let agent = head.agent.id;
    let queued = registry
        .submit_agent(&Origin::User, &follow_up(agent, "behind"), 11)
        .unwrap();
    let carry = [(head.run.id, UpdateSuspension::Carried)];
    // Not yet running: nothing is carried.
    assert!(
        registry
            .mark_update_carried_runs(&carry, 11)
            .unwrap()
            .is_empty()
    );
    assert_eq!(update_suspension(&registry.db, head.run.id).unwrap(), None);
    assert!(registry.claim_agent_dispatch(&head, 12).unwrap());
    let claimed = registry.agent_run(head.run.id).unwrap();
    registry
        .update_agent_run(
            head.run.id,
            claimed.revision,
            Update::Started {
                provider_key: "turn".into(),
            },
            12,
        )
        .unwrap();
    let marked = registry.mark_update_carried_runs(&carry, 13).unwrap();
    assert_eq!(marked, [head.run.id]);
    assert_eq!(
        update_suspension(&registry.db, head.run.id).unwrap(),
        Some(UpdateSuspension::Carried)
    );
    registry.clear_update_carried_runs(&marked).unwrap();
    assert_eq!(update_suspension(&registry.db, head.run.id).unwrap(), None);
    // A run whose process the update stops is marked as stopped.
    let stop = [(head.run.id, UpdateSuspension::Stopped)];
    let marked = registry.mark_update_carried_runs(&stop, 13).unwrap();
    assert_eq!(
        update_suspension(&registry.db, head.run.id).unwrap(),
        Some(UpdateSuspension::Stopped)
    );
    registry.clear_update_carried_runs(&marked).unwrap();
    assert_eq!(update_suspension(&registry.db, head.run.id).unwrap(), None);
    // A stop the update made stays a stop when it later carries the run.
    registry.mark_update_suspension(agent, 13).unwrap();
    let marked = registry.mark_update_carried_runs(&carry, 13).unwrap();
    assert!(marked.is_empty());
    registry.clear_update_carried_runs(&marked).unwrap();
    assert_eq!(
        update_suspension(&registry.db, head.run.id).unwrap(),
        Some(UpdateSuspension::Stopped)
    );
    registry.clear_update_suspension(head.run.id).unwrap();
    registry.mark_update_carried_runs(&carry, 13).unwrap();

    registry.interrupt_unproven_agent_runs(14).unwrap();
    let carried = registry.agent_run(head.run.id).unwrap();
    assert_eq!(carried.state, State::Cancelled);
    assert_eq!(
        carried.result.diagnostic.as_deref(),
        Some(CARRIED_THROUGH_UPDATE)
    );
    assert!(!registry.agent_has_unverified_run(agent).unwrap());
    assert!(registry.agent_run_is_queued(queued.run.id).unwrap());
}

/// An older daemon has no marks, and settles what remains running as
/// it always did.
#[test]
fn downgrading_drops_update_suspensions() {
    let (mut registry, directory, spawn) = fixture();
    let head = registry.submit_agent(&Origin::User, &spawn, 10).unwrap();
    assert!(registry.claim_agent_dispatch(&head, 11).unwrap());
    registry
        .mark_update_suspension(head.agent.id, 12)
        .unwrap()
        .unwrap();
    drop(registry);
    let path = directory.path().join("model.sqlite3");
    assert_eq!(
        super::super::schema::downgrade(&path, 38).unwrap(),
        Some(super::super::SCHEMA_VERSION)
    );
    let db = Connection::open(&path).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name LIKE 'agent_run_update_suspension%'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    drop(db);
    let mut registry = Registry::at(&path).unwrap();
    assert_eq!(update_suspension(&registry.db, head.run.id).unwrap(), None);
    registry.interrupt_unproven_agent_runs(13).unwrap();
    assert_eq!(
        registry.agent_run(head.run.id).unwrap().state,
        State::Interrupted
    );
}

/// A bound agent whose turn a confirmed update stopped, with a prompt
/// queued behind it.
fn turn_an_update_stopped(
    registry: &mut Registry,
    spawn: &Submit,
) -> (Accepted, RunId, HostedSession) {
    let (head, source) = agent_in_a_turn(registry, spawn);
    let queued = registry
        .submit_agent(&Origin::User, &follow_up(head.agent.id, "behind"), 3)
        .unwrap();
    assert_eq!(
        registry.mark_update_suspension(head.agent.id, 4).unwrap(),
        Some(head.run.id)
    );
    (head, queued.run.id, source)
}

/// Checks `run` went back to the head of its agent's queue, unfinished,
/// to carry on its turn, keeping the queue behind it.
pub(super) fn assert_carries_on(registry: &Registry, run: &Run, queued: RunId) {
    assert_eq!(run.state, State::Accepted, "{run:?}");
    assert_eq!(run.started_ms, Some(2));
    assert_eq!(run.provider_key.as_deref(), Some("turn"));
    assert_eq!(run.finished_ms, None);
    assert_eq!(run.result, ResultSummary::default());
    assert_eq!(registry.agent_run(run.id).unwrap(), *run);
    assert!(registry.agent_run_resumes_after_update(run.id).unwrap());
    assert_eq!(update_suspension(&registry.db, run.id).unwrap(), None);
    assert!(registry.agent_run_is_queued(run.id).unwrap());
    assert!(registry.agent_run_is_queued(queued).unwrap());
    assert_eq!(registry.run_ahead_of(queued).unwrap(), Some(run.id));
    assert!(!registry.agent_has_unverified_run(run.agent).unwrap());
}

/// The provider's report that the update stopped the turn takes the run
/// back to carry on, as the same run; the continuation's outcome is the
/// run's, and its first start stands.
#[test]
fn a_turn_an_update_stopped_carries_on_as_the_same_run() {
    let (mut registry, _directory, spawn) = fixture();
    let (head, queued, _source) = turn_an_update_stopped(&mut registry, &spawn);
    let running = registry.agent_run(head.run.id).unwrap();
    let back = registry
        .report_agent_run(
            head.run.id,
            running.revision,
            Update::Finished {
                state: State::Cancelled,
                result: ResultSummary {
                    text: "partial".into(),
                    ..Default::default()
                },
            },
            5,
        )
        .unwrap();
    assert_eq!(back.revision, running.revision + 1);
    assert_carries_on(&registry, &back, queued);
    // A stopped turn's late outcome is no outcome of the run, which
    // still carries on.
    for late in [State::Succeeded, State::Failed, State::Cancelled] {
        assert_eq!(
            registry
                .report_agent_run(
                    head.run.id,
                    back.revision,
                    Update::Finished {
                        state: late,
                        result: ResultSummary::default(),
                    },
                    6,
                )
                .unwrap(),
            back
        );
    }
    assert_carries_on(&registry, &back, queued);
    let again = Accepted {
        agent: registry.agent(head.agent.id).unwrap(),
        run: back.clone(),
        created: true,
    };
    assert!(registry.claim_agent_dispatch(&again, 6).unwrap());
    assert!(!registry.agent_run_is_queued(head.run.id).unwrap());
    let carrying_on = registry
        .report_agent_run(
            head.run.id,
            back.revision,
            Update::Started {
                provider_key: "continued".into(),
            },
            7,
        )
        .unwrap();
    assert_eq!(carrying_on.started_ms, Some(2));
    let done = registry
        .report_agent_run(
            head.run.id,
            carrying_on.revision,
            Update::Finished {
                state: State::Succeeded,
                result: ResultSummary {
                    text: "finished".into(),
                    ..Default::default()
                },
            },
            8,
        )
        .unwrap();
    assert_eq!(done.state, State::Succeeded);
    assert_eq!(done.result.text, "partial\n\nfinished");
    assert!(
        !registry
            .agent_run_resumes_after_update(head.run.id)
            .unwrap()
    );
    assert!(registry.agent_run_is_queued(queued).unwrap());
    assert_eq!(registry.run_ahead_of(queued).unwrap(), None);
}

/// A daemon lost before the provider reported the stop leaves the run
/// to carry on with the next, as does a graceful stop of its process.
#[test]
fn a_turn_an_update_stopped_carries_on_after_a_restart_or_its_process_stopping() {
    for stop in [false, true] {
        let (mut registry, _directory, spawn) = fixture();
        let (head, queued, source) = turn_an_update_stopped(&mut registry, &spawn);
        if stop {
            assert!(registry.stop_agent_process(&source, 5).unwrap());
            assert!(registry.agent_process_ended(head.agent.id).unwrap());
        } else {
            registry.interrupt_unproven_agent_runs(5).unwrap();
        }
        let back = registry.agent_run(head.run.id).unwrap();
        assert_carries_on(&registry, &back, queued);
        // Settling again changes nothing.
        registry.interrupt_unproven_agent_runs(6).unwrap();
        assert_eq!(registry.agent_run(head.run.id).unwrap(), back);
    }
}

/// A turn ends as stopped, without carrying on, where its owner decides
/// what the agent does next: a person took it over, or its owner
/// interrupted it too. A lost provider's interruption is the update's,
/// and either way the queue behind it needs nobody to look first.
#[test]
fn a_turn_an_update_stopped_ends_as_stopped_where_it_cannot_carry_on() {
    for (case, interrupted) in [
        ("interactive", false),
        ("interactive", true),
        ("owner", false),
        ("owner", true),
    ] {
        let (mut registry, _directory, spawn) = fixture();
        let (head, queued, _source) = turn_an_update_stopped(&mut registry, &spawn);
        let diagnostic = if case == "owner" {
            assert_eq!(
                registry
                    .forgo_update_continuations(head.agent.id, 5)
                    .unwrap(),
                Forgone {
                    ended: false,
                    stopping: true
                }
            );
            // The update's mark stays, so the run still ends as the
            // update's, but nothing carries it on.
            assert_eq!(
                update_suspension(&registry.db, head.run.id).unwrap(),
                Some(UpdateSuspension::Stopped)
            );
            Some(if interrupted {
                STOPPED_FOR_UPDATE_UNCONFIRMED
            } else {
                STOPPED_FOR_UPDATE_BRIEF
            })
        } else {
            registry
                .claim_agent_interaction(head.agent.id, None)
                .unwrap();
            Some(if interrupted {
                STOPPED_FOR_UPDATE_UNCONFIRMED
            } else {
                STOPPED_FOR_UPDATE
            })
        };
        let running = registry.agent_run(head.run.id).unwrap();
        let ended = registry
            .report_agent_run(
                head.run.id,
                running.revision,
                Update::Finished {
                    state: if interrupted {
                        State::Interrupted
                    } else {
                        State::Cancelled
                    },
                    result: ResultSummary::default(),
                },
                5,
            )
            .unwrap();
        assert_eq!(ended.state, State::Cancelled, "{case}");
        assert_eq!(ended.result.diagnostic.as_deref(), diagnostic, "{case}");
        assert!(
            !registry
                .agent_run_resumes_after_update(head.run.id)
                .unwrap()
        );
        assert!(!registry.agent_has_unverified_run(head.agent.id).unwrap());
        assert!(registry.agent_run_is_queued(queued).unwrap());
    }
}

/// An owner interrupting an agent whose run waits to carry on the turn
/// an update stopped ends that run as the update stopped it, and the
/// queue goes on. A turn the update carries keeps its mark.
#[test]
fn interrupting_a_run_waiting_to_carry_on_ends_it_as_stopped() {
    let (mut registry, _directory, spawn) = fixture();
    let (head, queued, _source) = turn_an_update_stopped(&mut registry, &spawn);
    let running = registry.agent_run(head.run.id).unwrap();
    let back = registry
        .report_agent_run(
            head.run.id,
            running.revision,
            Update::Finished {
                state: State::Cancelled,
                result: ResultSummary::default(),
            },
            5,
        )
        .unwrap();
    assert_carries_on(&registry, &back, queued);
    assert_eq!(
        registry
            .forgo_update_continuations(head.agent.id, 6)
            .unwrap(),
        Forgone {
            ended: true,
            stopping: false
        }
    );
    let ended = registry.agent_run(head.run.id).unwrap();
    assert_eq!(ended.state, State::Cancelled);
    assert_eq!(ended.revision, back.revision + 1);
    assert_eq!(
        ended.result.diagnostic.as_deref(),
        Some(STOPPED_FOR_UPDATE_BRIEF)
    );
    assert!(
        !registry
            .agent_run_resumes_after_update(head.run.id)
            .unwrap()
    );
    assert!(!registry.agent_has_unverified_run(head.agent.id).unwrap());
    assert!(registry.agent_run_is_queued(queued).unwrap());
    assert_eq!(registry.run_ahead_of(queued).unwrap(), None);
    // Nothing is left to forgo.
    assert_eq!(
        registry
            .forgo_update_continuations(head.agent.id, 7)
            .unwrap(),
        Forgone {
            ended: false,
            stopping: false
        }
    );

    let (mut registry, _directory, spawn) = fixture();
    let (head, _source) = agent_in_a_turn(&mut registry, &spawn);
    assert_eq!(
        registry
            .mark_update_carried_runs(&[(head.run.id, UpdateSuspension::Carried)], 4)
            .unwrap(),
        vec![head.run.id]
    );
    assert_eq!(
        registry
            .forgo_update_continuations(head.agent.id, 5)
            .unwrap(),
        Forgone {
            ended: false,
            stopping: false
        }
    );
    assert_eq!(
        update_suspension(&registry.db, head.run.id).unwrap(),
        Some(UpdateSuspension::Carried)
    );
}

/// A daemon lost after it sent a run to carry on its turn, before the
/// provider started it, leaves the run to be sent again by the next, even
/// when a second update stopped it meanwhile, or its retained provider
/// was lost; unless its owner interrupted it, when it ends as stopped.
/// Either way the queue needs nobody to look first.
#[test]
fn a_continuation_lost_before_it_started_is_sent_again() {
    for case in ["restart", "second update", "lost provider", "forgone"] {
        let (mut registry, _directory, spawn) = fixture();
        let (head, queued, _source) = turn_an_update_stopped(&mut registry, &spawn);
        registry.interrupt_unproven_agent_runs(5).unwrap();
        let back = registry.agent_run(head.run.id).unwrap();
        let claim = Accepted {
            agent: registry.agent(head.agent.id).unwrap(),
            run: back.clone(),
            created: true,
        };
        assert!(registry.claim_agent_dispatch(&claim, 6).unwrap());
        match case {
            "second update" => assert_eq!(
                registry.mark_update_suspension(head.agent.id, 7).unwrap(),
                Some(head.run.id)
            ),
            "forgone" => assert_eq!(
                registry
                    .forgo_update_continuations(head.agent.id, 7)
                    .unwrap(),
                Forgone {
                    ended: false,
                    stopping: true
                }
            ),
            _ => {}
        }
        if case == "lost provider" {
            registry
                .report_agent_run(
                    head.run.id,
                    back.revision,
                    Update::Finished {
                        state: State::Interrupted,
                        result: ResultSummary::default(),
                    },
                    8,
                )
                .unwrap();
        } else {
            registry.interrupt_unproven_agent_runs(8).unwrap();
        }
        let run = registry.agent_run(head.run.id).unwrap();
        assert!(
            !registry.agent_has_unverified_run(head.agent.id).unwrap(),
            "{case}"
        );
        if case == "forgone" {
            assert_eq!(run.state, State::Cancelled, "{case}");
            assert_eq!(
                run.result.diagnostic.as_deref(),
                Some(STOPPED_FOR_UPDATE_UNCONFIRMED),
                "{case}"
            );
            assert_eq!(registry.run_ahead_of(queued).unwrap(), None);
        } else {
            assert_eq!(run.revision, back.revision + 1, "{case}");
            assert_carries_on(&registry, &run, queued);
        }
    }
}

/// A run a dispatcher already claimed to carry on its turn is that
/// dispatcher's to end: forgoing it tells the dispatcher to send nothing.
/// A daemon lost while its owner's interrupt stopped a turn the update
/// stopped too still settles that run as the update's.
#[test]
fn forgoing_a_claimed_or_lost_continuation_keeps_the_queue_going() {
    let (mut registry, _directory, spawn) = fixture();
    let (head, queued, _source) = turn_an_update_stopped(&mut registry, &spawn);
    registry.interrupt_unproven_agent_runs(5).unwrap();
    let back = registry.agent_run(head.run.id).unwrap();
    let claim = Accepted {
        agent: registry.agent(head.agent.id).unwrap(),
        run: back.clone(),
        created: true,
    };
    assert!(registry.claim_agent_dispatch(&claim, 6).unwrap());
    assert_eq!(
        registry
            .forgo_update_continuations(head.agent.id, 7)
            .unwrap(),
        Forgone {
            ended: false,
            stopping: true
        }
    );
    assert!(
        registry
            .agent_run_continuation_forgone(head.run.id)
            .unwrap()
    );
    assert_eq!(registry.agent_run(head.run.id).unwrap(), back);
    // The dispatcher's refusal ends it as the update stopped it.
    let ended = registry
        .update_agent_run(
            head.run.id,
            back.revision,
            Update::Finished {
                state: State::Cancelled,
                result: ResultSummary {
                    diagnostic: Some("its owner interrupted it".into()),
                    ..Default::default()
                },
            },
            8,
        )
        .unwrap();
    assert_eq!(
        ended.result.diagnostic.as_deref(),
        Some(STOPPED_FOR_UPDATE_BRIEF)
    );
    assert!(
        !registry
            .agent_run_continuation_forgone(head.run.id)
            .unwrap()
    );
    assert!(registry.agent_run_is_queued(queued).unwrap());
    assert_eq!(registry.run_ahead_of(queued).unwrap(), None);

    let (mut registry, _directory, spawn) = fixture();
    let (head, queued, _source) = turn_an_update_stopped(&mut registry, &spawn);
    assert_eq!(
        registry
            .forgo_update_continuations(head.agent.id, 5)
            .unwrap(),
        Forgone {
            ended: false,
            stopping: true
        }
    );
    registry.interrupt_unproven_agent_runs(6).unwrap();
    let ended = registry.agent_run(head.run.id).unwrap();
    assert_eq!(ended.state, State::Cancelled, "{ended:?}");
    assert_eq!(
        ended.result.diagnostic.as_deref(),
        Some(STOPPED_FOR_UPDATE_UNCONFIRMED)
    );
    assert!(!registry.agent_has_unverified_run(head.agent.id).unwrap());
    assert!(registry.agent_run_is_queued(queued).unwrap());
    assert_eq!(registry.run_ahead_of(queued).unwrap(), None);

    // Closing the agent promises nothing of what was queued.
    let (mut registry, _directory, spawn) = fixture();
    let (head, _queued, _source) = turn_an_update_stopped(&mut registry, &spawn);
    let running = registry.agent_run(head.run.id).unwrap();
    let closed = registry.cancel_agent_run_at_close(&running, 5).unwrap();
    assert_eq!(closed.state, State::Cancelled);
    assert_eq!(
        closed.result.diagnostic.as_deref(),
        Some(STOPPED_FOR_UPDATE_BRIEF)
    );
}

/// A run that cannot carry on its turn, as when its conversation cannot
/// reopen, ends as the update stopped it, and the queue goes on.
#[test]
fn a_turn_that_cannot_carry_on_ends_as_stopped_and_frees_its_queue() {
    let (mut registry, _directory, spawn) = fixture();
    let (head, queued, _source) = turn_an_update_stopped(&mut registry, &spawn);
    let running = registry.agent_run(head.run.id).unwrap();
    let back = registry
        .report_agent_run(
            head.run.id,
            running.revision,
            Update::Finished {
                state: State::Cancelled,
                result: ResultSummary::default(),
            },
            5,
        )
        .unwrap();
    let ended = registry
        .update_agent_run(
            head.run.id,
            back.revision,
            Update::Finished {
                state: State::Failed,
                result: ResultSummary {
                    diagnostic: Some("Cannot reopen the agent's conversation: it is gone.".into()),
                    ..Default::default()
                },
            },
            6,
        )
        .unwrap();
    assert_eq!(ended.state, State::Cancelled);
    assert_eq!(
        ended.result.diagnostic.as_deref(),
        Some(
            "Stopped by a cagents update, which could not continue it: Cannot reopen the agent's conversation: it is gone. Prompts queued behind it are sent after the update, in order"
        )
    );
    assert!(
        !registry
            .agent_run_resumes_after_update(head.run.id)
            .unwrap()
    );
    assert!(!registry.agent_has_unverified_run(head.agent.id).unwrap());
    assert!(registry.agent_run_is_queued(queued).unwrap());
    assert_eq!(registry.run_ahead_of(queued).unwrap(), None);
}

/// An older daemon would send a run waiting to carry on its turn as its
/// prompt again, so downgrading ends it as the update stopped it.
#[test]
fn downgrading_ends_runs_waiting_to_carry_on() {
    let (mut registry, directory, spawn) = fixture();
    let (head, queued, _source) = turn_an_update_stopped(&mut registry, &spawn);
    registry.interrupt_unproven_agent_runs(5).unwrap();
    let back = registry.agent_run(head.run.id).unwrap();
    assert!(
        registry
            .agent_run_resumes_after_update(head.run.id)
            .unwrap()
    );
    drop(registry);
    let path = directory.path().join("model.sqlite3");
    assert_eq!(
        super::super::schema::downgrade(&path, 40).unwrap(),
        Some(super::super::SCHEMA_VERSION)
    );
    let db = Connection::open(&path).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name LIKE 'agent_run_update_resumption%'
                     OR name LIKE 'agent_run_update_forgone%'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    drop(db);
    let registry = Registry::at(&path).unwrap();
    let ended = registry.agent_run(head.run.id).unwrap();
    assert_eq!(ended.state, State::Cancelled);
    assert_eq!(ended.revision, back.revision + 1);
    assert!(ended.finished_ms.is_some());
    assert_eq!(ended.result.diagnostic.as_deref(), Some(STOPPED_FOR_UPDATE));
    assert!(!registry.agent_has_unverified_run(head.agent.id).unwrap());
    assert!(registry.agent_run_is_queued(queued).unwrap());
    assert_eq!(registry.run_ahead_of(queued).unwrap(), None);
}

#[test]
fn continuation_replaces_the_uncertain_slot_and_keeps_the_old_run() {
    let (mut registry, directory, mut spawn) = fixture();
    let head = registry.submit_agent(&Origin::User, &spawn, 10).unwrap();
    let agent = head.agent.id;
    let queued = registry
        .submit_agent(&Origin::User, &follow_up(agent, "before-restart"), 11)
        .unwrap();
    assert!(registry.claim_agent_dispatch(&head, 12).unwrap());
    let pending = source_since_boot();
    registry.reserve_agent_launch(agent, &pending).unwrap();
    registry.interrupt_unproven_agent_runs(13).unwrap();
    let interrupted = registry.agent_run(head.run.id).unwrap();
    for index in 1..concurrency::DEFAULT_TOTAL {
        spawn.idempotency_key = format!("other-{index}");
        registry.submit_agent(&Origin::User, &spawn, 14).unwrap();
    }
    spawn.idempotency_key = "needs-a-slot".into();
    let AcceptanceError::LimitReached(refusal) = registry
        .submit_agent(&Origin::User, &spawn, 15)
        .unwrap_err()
    else {
        panic!("the interrupted run already holds the slot");
    };
    assert_eq!(refusal.running, concurrency::DEFAULT_TOTAL);
    assert!(
        refusal
            .holders
            .iter()
            .any(|holder| holder.run == interrupted.id)
    );

    let request = follow_up(agent, "continue");
    let refuse = registry
        .submit_agent(&Origin::User, &request, 15)
        .unwrap_err()
        .to_string();
    assert!(
        refuse.contains("interrupted without proof of its outcome"),
        "{refuse}"
    );
    assert!(refuse.contains(&interrupted.id.to_string()), "{refuse}");

    let submit = |registry: &mut Registry, origin: &Origin, acknowledges| {
        registry.submit_agent_with_spec(
            origin,
            &request,
            Selection::default(),
            Some(acknowledges),
            16,
        )
    };
    let foreign = capacity_child_origin(&mut registry);
    assert!(
        submit(&mut registry, &foreign, interrupted.id)
            .unwrap_err()
            .to_string()
            .contains("does not own")
    );
    assert!(submit(&mut registry, &Origin::User, queued.run.id).is_err());

    assert!(
        submit(&mut registry, &Origin::User, interrupted.id)
            .unwrap_err()
            .to_string()
            .contains("unresolved provider launch")
    );
    assert_eq!(registry.standing_agent_run(agent).unwrap(), interrupted);
    registry.bind_agent(agent, None, pending).unwrap();
    let refuse = registry
        .submit_agent(&Origin::User, &request, 15)
        .unwrap_err()
        .to_string();
    assert!(refuse.contains(&interrupted.id.to_string()), "{refuse}");

    // Both a discarded queued run and the slot transfer wait for the
    // continuation to commit successfully.
    registry
        .db
        .execute_batch(
            "CREATE TEMP TRIGGER refuse_continuation BEFORE INSERT ON agent_run_continuations
             BEGIN SELECT RAISE(ABORT, 'fixture refused continuation'); END;",
        )
        .unwrap();
    assert!(submit(&mut registry, &Origin::User, interrupted.id).is_err());
    assert_eq!(
        registry.agent_run(queued.run.id).unwrap().state,
        State::Accepted
    );
    assert_eq!(registry.standing_agent_run(agent).unwrap(), interrupted);
    registry
        .db
        .execute_batch("DROP TRIGGER refuse_continuation;")
        .unwrap();

    let accepted = submit(&mut registry, &Origin::User, interrupted.id).unwrap();
    assert_eq!(accepted.agent.id, agent);
    let queued = registry.agent_run(queued.run.id).unwrap();
    assert_eq!(queued.state, State::Failed);
    assert_eq!(queued.result.diagnostic.as_deref(), Some(UNVERIFIED_BEHIND));
    assert!(!registry.agent_has_unverified_run(agent).unwrap());
    assert_eq!(registry.agent_run(interrupted.id).unwrap(), interrupted);
    assert_eq!(registry.standing_agent_run(agent).unwrap(), accepted.run);
    assert_eq!(
        registry.unfinished_agent_runs(agent).unwrap().as_slice(),
        std::slice::from_ref(&accepted.run)
    );

    let AcceptanceError::LimitReached(refusal) = registry
        .submit_agent(&Origin::User, &spawn, 17)
        .unwrap_err()
    else {
        panic!("the continuation must take exactly the interrupted run's slot");
    };
    assert_eq!(refusal.running, concurrency::DEFAULT_TOTAL);
    assert!(
        refusal
            .holders
            .iter()
            .any(|holder| holder.run == accepted.run.id)
    );
    assert!(
        !refusal
            .holders
            .iter()
            .any(|holder| holder.run == interrupted.id)
    );

    drop(registry);
    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    let retry = submit(&mut registry, &Origin::User, interrupted.id).unwrap();
    assert!(!retry.created);
    assert_eq!(retry.run, accepted.run);
    let unnamed = registry.submit_agent(&Origin::User, &request, 18).unwrap();
    assert!(!unnamed.created);
    assert_eq!(unnamed.run, accepted.run);

    finish_capacity_run(&mut registry, &accepted);
    assert!(
        registry
            .submit_agent(&Origin::User, &spawn, 31)
            .unwrap()
            .created
    );
    let next = registry
        .submit_agent(&Origin::User, &follow_up(agent, "ordinary"), 32)
        .unwrap_err();
    assert!(matches!(next, AcceptanceError::LimitReached(_)));
}

/// Continuing past a run that ended without proof of its outcome ends what
/// waited behind it. A message among that goes back to wait, so its run
/// doesn't ask for it to be sent again.
#[test]
fn a_message_behind_a_cut_off_run_says_it_still_arrives() {
    use crate::agent_execution::mailbox::State as Mail;
    let (mut registry, _directory, spawn) = fixture();
    let head = registry.submit_agent(&Origin::User, &spawn, 1).unwrap();
    let agent = head.agent.id;
    // Claimed and never confirmed started, it can't go on by itself.
    assert!(registry.claim_agent_dispatch(&head, 2).unwrap());
    let source = source();
    registry.bind_agent(agent, None, source.clone()).unwrap();
    registry.register_agent_authority(&source).unwrap();
    let (message, queued) = message_run(&mut registry, &head.agent, &source, 3);
    assert_eq!(message_state(&registry, &message), Mail::Delivered);
    registry.interrupt_unproven_agent_runs(4).unwrap();

    registry
        .submit_agent_with_spec(
            &Origin::User,
            &follow_up(agent, "continue"),
            Selection::default(),
            Some(head.run.id),
            5,
        )
        .unwrap();
    let run = registry.agent_run(queued.run.id).unwrap();
    assert_eq!(run.state, State::Failed);
    assert_eq!(
        run.result.diagnostic.as_deref(),
        Some(UNVERIFIED_BEHIND_MESSAGE)
    );
    assert_eq!(message_state(&registry, &message), Mail::Pending);
}

#[test]
fn an_old_acknowledgment_cannot_clear_a_new_interruption() {
    let (mut registry, directory, request) = fixture();
    let first = registry.submit_agent(&Origin::User, &request, 10).unwrap();
    assert!(registry.claim_agent_dispatch(&first, 11).unwrap());
    registry.interrupt_unproven_agent_runs(12).unwrap();

    let follow_up = follow_up(first.agent.id, "continue");
    let continue_run = |registry: &mut Registry, request: &Submit, interrupted| {
        registry.submit_agent_with_spec(
            &Origin::User,
            request,
            Selection::default(),
            Some(interrupted),
            13,
        )
    };
    let second = continue_run(&mut registry, &follow_up, first.run.id).unwrap();
    assert!(registry.claim_agent_dispatch(&second, 14).unwrap());
    registry.interrupt_unproven_agent_runs(15).unwrap();

    let retry = continue_run(&mut registry, &follow_up, first.run.id).unwrap();
    assert!(!retry.created);
    assert_eq!(retry.run.id, second.run.id);
    assert_eq!(retry.run.state, State::Interrupted);
    let different = Submit {
        idempotency_key: "different".into(),
        ..follow_up.clone()
    };
    let stale = continue_run(&mut registry, &different, first.run.id).unwrap_err();
    assert!(stale.to_string().contains(&second.run.id.to_string()));
    // A retry that names no run finds what was accepted; one that names
    // another run asks for something else.
    let unnamed = registry
        .previous_agent_acceptance(&Origin::User, &follow_up)
        .unwrap()
        .unwrap();
    assert_eq!(unnamed.run.id, second.run.id);
    assert!(continue_run(&mut registry, &follow_up, second.run.id).is_err());
    let third = continue_run(&mut registry, &different, second.run.id).unwrap();
    drop(registry);
    let db = directory.path().join("model.sqlite3");
    Registry::downgrade_at(&db, 36).unwrap();
    let mut registry = Registry::at(&db).unwrap();
    for (request, interrupted, continuation) in [
        (&follow_up, first.run.id, second.run.id),
        (&different, second.run.id, third.run.id),
    ] {
        let retry = continue_run(&mut registry, request, interrupted).unwrap();
        assert!(!retry.created);
        assert_eq!(retry.run.id, continuation);
    }
    assert!(!registry.agent_has_unverified_run(first.agent.id).unwrap());
    assert_eq!(
        registry.standing_agent_run(first.agent.id).unwrap(),
        third.run
    );
    for run in [first.run.id, second.run.id] {
        assert_eq!(registry.agent_run(run).unwrap().state, State::Interrupted);
    }
}

/// A configured limit replaces the default in every connection opened from
/// the registry, as soon as it changes.
#[test]
fn a_configured_limit_replaces_the_default_in_every_connection() {
    let (mut registry, directory, mut request) = fixture();
    let configuration = directory.path().join("configuration");
    std::fs::create_dir(&configuration).unwrap();
    let configure =
        |text: &str| std::fs::write(configuration.join(concurrency::FILE_NAME), text).unwrap();
    registry.use_concurrency(concurrency::Setting::in_directory(configuration.clone()));
    // The limit each caller once had is still in the file, and ignored.
    configure("per_caller = 1\ntotal = 3\n");
    let mut connection = registry.execution_connection().unwrap();
    let [first, automation] = [(); 2].map(|()| Origin::Automation {
        id: uuid::Uuid::new_v4(),
    });
    for index in 0..2 {
        request.idempotency_key = format!("configured-{index}");
        registry.submit_agent(&first, &request, 10).unwrap();
    }
    request.idempotency_key = "configured-third".into();
    let third = connection.submit_agent(&automation, &request, 12).unwrap();
    request.idempotency_key = "configured-total".into();
    let refused = registry
        .submit_agent(&automation, &request, 13)
        .unwrap_err();
    assert!(
        matches!(&refused, AcceptanceError::LimitReached(refusal)
            if refusal.running == 3
                && refusal.limit == 3
                // Only the automation's own run is named.
                && refusal.holders.iter().map(|holder| holder.run).eq([third.run.id])),
        "{refused}"
    );
    // Raising the limit admits the same request at once, unchanged.
    configure("total = 50\n");
    assert!(
        connection
            .submit_agent(&automation, &request, 14)
            .unwrap()
            .created
    );
}

#[test]
fn competing_transactions_take_the_last_slot_once() {
    let (mut registry, _directory, mut request) = fixture();
    let origin = Origin::User;
    let count = concurrency::DEFAULT_TOTAL - 1;
    for index in 0..count {
        request.idempotency_key = format!("before-race-{index}");
        registry.submit_agent(&origin, &request, 10).unwrap();
    }
    let before = registry.model().unwrap();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let mut workers = Vec::new();
    for index in 0..2 {
        let mut connection = registry.execution_connection().unwrap();
        let mut request = request.clone();
        request.idempotency_key = format!("race-{index}");
        let origin = origin.clone();
        let barrier = barrier.clone();
        workers.push(std::thread::spawn(move || {
            barrier.wait();
            connection.submit_agent(&origin, &request, 40)
        }));
    }
    let results = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    let rejected = results
        .iter()
        .find_map(|result| result.as_ref().err())
        .unwrap();
    assert!(rejected.to_string().contains("concurrency limit"));
    assert_eq!(registry.agents(Some(&origin)).unwrap().len(), count + 1);
    assert_eq!(
        registry.model().unwrap().channels.len(),
        before.channels.len() + 1
    );
}

#[test]
fn exact_turn_and_revision_keep_late_results_from_overwriting_another_run() {
    let (mut registry, _directory, request) = fixture();
    let accepted = registry.submit_agent(&Origin::User, &request, 10).unwrap();
    assert!(
        registry
            .update_agent_run(
                accepted.run.id,
                1,
                Update::Finished {
                    state: State::Succeeded,
                    result: Default::default(),
                },
                20
            )
            .is_err()
    );
    let started = registry
        .update_agent_run(
            accepted.run.id,
            1,
            Update::Started {
                provider_key: "provider-first".into(),
            },
            20,
        )
        .unwrap();
    let finished = registry
        .update_agent_run(
            started.id,
            started.revision,
            Update::Finished {
                state: State::Succeeded,
                result: Default::default(),
            },
            30,
        )
        .unwrap();
    let followup = Submit {
        name: None,
        destination: Destination::Existing(accepted.agent.id),
        prompt: "Next".into(),
        idempotency_key: "next".into(),
    };
    let next = registry.submit_agent(&Origin::User, &followup, 40).unwrap();
    assert!(
        registry
            .update_agent_run(
                finished.id,
                finished.revision,
                Update::Finished {
                    state: State::Failed,
                    result: Default::default(),
                },
                50
            )
            .is_err()
    );
    assert_eq!(registry.agent_run(next.run.id).unwrap(), next.run);
    assert_eq!(registry.agent_run(finished.id).unwrap(), finished);
    assert!(
        registry
            .submit_agent(
                &Origin::Automation {
                    id: uuid::Uuid::new_v4()
                },
                &followup,
                60
            )
            .unwrap_err()
            .to_string()
            .contains("own")
    );
}

#[test]
fn update_agent_settings_updates_spec_bumps_sequence_and_preserves_run_requests() {
    let (mut registry, _directory, request) = fixture();
    let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let id = accepted.agent.id;
    let seq_before = registry.model().unwrap().sequence;

    assert!(
        registry
            .update_agent_settings(id, Some("sonnet".into()), Some("high".into()))
            .unwrap()
    );
    let seq_after = registry.model().unwrap().sequence;
    assert!(seq_after > seq_before);
    let updated = registry.agent(id).unwrap();
    assert_eq!(updated.spec.model.as_deref(), Some("sonnet"));
    assert_eq!(updated.spec.reasoning_effort.as_deref(), Some("high"));

    // Repeating identical settings is a no-op with no sequence bump.
    assert!(
        !registry
            .update_agent_settings(id, Some("sonnet".into()), Some("high".into()))
            .unwrap()
    );
    assert_eq!(registry.model().unwrap().sequence, seq_after);

    // Clearing reasoning effort persists `None`.
    assert!(
        registry
            .update_agent_settings(id, Some("haiku".into()), None)
            .unwrap()
    );
    let cleared = registry.agent(id).unwrap();
    assert_eq!(cleared.spec.model.as_deref(), Some("haiku"));
    assert_eq!(cleared.spec.reasoning_effort, None);

    // Original submitted run record stays intact (idempotency record).
    let run = registry.agent_run(accepted.run.id).unwrap();
    assert_eq!(run.id, accepted.run.id);

    // Closed agents are ignored.
    for run in registry.unfinished_agent_runs(id).unwrap() {
        registry.cancel_agent_run_at_close(&run, 2).unwrap();
    }
    registry.close_agent(&Origin::User, id).unwrap();
    assert!(
        !registry
            .update_agent_settings(id, Some("opus".into()), Some("xhigh".into()))
            .unwrap()
    );
    assert_eq!(
        registry.agent(id).unwrap().spec.model.as_deref(),
        Some("haiku")
    );

    // `update_agent_settings_for_session` updates open bound agents, normalizes
    // Claude `"default"` -> `None`, ignores unbound/closed sessions, and bumps
    // sequence for observable execution deltas.
    let mut claude_req = request.clone();
    claude_req.idempotency_key = "claude-session-sync".into();
    let second = registry
        .submit_agent(&Origin::User, &claude_req, 10)
        .unwrap();
    let unbound_session = TerminalId::new();
    assert!(
        !registry
            .update_agent_settings_for_session(
                unbound_session,
                Some("opus".into()),
                Some("high".into()),
                crate::host::agent_execution::settings::normalize_recorded_model,
            )
            .unwrap()
    );
    let chat_session = crate::chat::Session {
        id: TerminalId::new(),
        launch: crate::chat::Launch {
            provider: Provider::Claude,
            recipe: crate::model::LaunchRecipe {
                program: "claude".into(),
                arguments: Vec::new(),
                working_directory: "/tmp".into(),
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
    };
    registry
        .bind_agent(
            second.agent.id,
            None,
            HostedSession::Chat(chat_session.clone()),
        )
        .unwrap();
    let before_delta_seq = registry.model().unwrap().sequence;
    assert!(
        registry
            .update_agent_settings_for_session(
                chat_session.id,
                Some("opus".into()),
                Some("high".into()),
                crate::host::agent_execution::settings::normalize_recorded_model,
            )
            .unwrap()
    );
    assert!(registry.model().unwrap().sequence > before_delta_seq);
    assert_eq!(
        registry
            .agent(second.agent.id)
            .unwrap()
            .spec
            .model
            .as_deref(),
        Some("opus")
    );
    // Claude `"default"` normalizes to `None`.
    assert!(
        registry
            .update_agent_settings_for_session(
                chat_session.id,
                Some("default".into()),
                Some("low".into()),
                crate::host::agent_execution::settings::normalize_recorded_model,
            )
            .unwrap()
    );
    let normalized = registry.agent(second.agent.id).unwrap();
    assert_eq!(normalized.spec.model, None);
    assert_eq!(normalized.spec.reasoning_effort.as_deref(), Some("low"));
}

#[test]
fn adopt_authenticated_terminal_ignores_mutable_observations_and_rejects_proofless_or_foreign() {
    let (mut registry, directory, request) = fixture();
    let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let id = TerminalId::new();
    let launch = crate::model::LaunchRecipe {
        program: "/usr/local/bin/claude".into(),
        arguments: vec!["auth".into(), "login".into(), "--claudeai".into()],
        working_directory: directory.path().to_path_buf(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let launch_hint = crate::model::agent_recovery::observed_hint_from_launch(&launch)
        .expect("provider launch produces recognized hint");
    let proof = |incarnation: &str| crate::model::HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("session"),
        boot_id: crate::model::BootId::new("boot"),
        host_incarnation: crate::model::HostIncarnation::new(incarnation),
    };
    let detached = |incarnation: &str| crate::model::TerminalContinuity::DetachedSameBoot {
        host_session_id: crate::model::HostSessionId::new("session"),
        boot_id: crate::model::BootId::new("boot"),
        host_incarnation: crate::model::HostIncarnation::new(incarnation),
    };
    let live = |incarnation: &str| crate::model::TerminalContinuity::Live {
        host_session_id: crate::model::HostSessionId::new("session"),
        boot_id: crate::model::BootId::new("boot"),
        host_incarnation: crate::model::HostIncarnation::new(incarnation),
    };
    let terminal = |continuity, resume_hint, transcript_path| crate::model::TerminalSession {
        id,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        launch: launch.clone(),
        transcript_path,
        resume_hint,
        continuity,
    };

    // Daemon B's authority was stored as DetachedSameBoot + launch hint while
    // the holder retained DetachedSameBoot + resume_hint: None.
    let stored_authority = HostedSession::Terminal(terminal(
        detached("daemon-b"),
        Some(launch_hint.clone()),
        Some(directory.path().join("learned.log")),
    ));
    let learned_hint = Some("claude --resume learned-conversation".to_owned());
    let stored_agent = HostedSession::Terminal(terminal(
        live("daemon-b"),
        learned_hint.clone(),
        Some(directory.path().join("agent.log")),
    ));
    let token = registry
        .register_agent_authority(&stored_authority)
        .unwrap();
    registry
        .bind_agent(accepted.agent.id, None, stored_agent)
        .unwrap();

    // Holder discovery reports DetachedSameBoot with resume_hint: None and no transcript.
    let holder_source = HostedSession::Terminal(terminal(detached("daemon-b"), None, None));

    // Proofless successor must be rejected before touching any row.
    let relaunch_successor = HostedSession::Terminal(terminal(
        crate::model::TerminalContinuity::RelaunchAvailable {
            recipe: launch.clone(),
            last_exit: None,
        },
        None,
        None,
    ));
    assert!(
        registry
            .adopt_authenticated_agent_session(
                std::slice::from_ref(&holder_source),
                &relaunch_successor,
            )
            .unwrap_err()
            .contains("Only proved live terminal lineage")
    );
    assert_eq!(
        registry.checked_agent_authority_source(&token).unwrap(),
        Some(stored_authority.clone())
    );

    // Foreign proof, changed launch, and incomplete proof must all be rejected.
    let successor_c = HostedSession::Terminal(terminal(
        detached("daemon-c"),
        Some(launch_hint.clone()),
        None,
    ));
    let foreign = HostedSession::Terminal(terminal(detached("unrelated"), None, None));
    assert!(
        registry
            .adopt_authenticated_agent_session(std::slice::from_ref(&foreign), &successor_c)
            .unwrap_err()
            .contains("belongs to another session lineage")
    );
    let mut different_launch = terminal(detached("daemon-b"), None, None);
    different_launch.launch.arguments.push("--extra".into());
    assert!(
        registry
            .adopt_authenticated_agent_session(
                &[HostedSession::Terminal(different_launch)],
                &successor_c,
            )
            .unwrap_err()
            .contains("belongs to another session lineage")
    );
    let mut different_origin = terminal(detached("daemon-b"), None, None);
    different_origin.recovery_origin = Some(TerminalId::new());
    assert!(
        registry
            .adopt_authenticated_agent_session(
                &[HostedSession::Terminal(different_origin)],
                &successor_c,
            )
            .unwrap_err()
            .contains("belongs to another session lineage")
    );
    let mut different_predecessor = terminal(detached("daemon-b"), None, None);
    different_predecessor.predecessor = Some(TerminalId::new());
    assert!(
        registry
            .adopt_authenticated_agent_session(
                &[HostedSession::Terminal(different_predecessor)],
                &successor_c,
            )
            .unwrap_err()
            .contains("belongs to another session lineage")
    );
    let incomplete = HostedSession::Terminal(terminal(
        crate::model::TerminalContinuity::DetachedSameBoot {
            host_session_id: crate::model::HostSessionId::new(""),
            boot_id: proof("daemon-b").boot_id,
            host_incarnation: proof("daemon-b").host_incarnation,
        },
        None,
        None,
    ));
    assert!(
        registry
            .adopt_authenticated_agent_session(std::slice::from_ref(&incomplete), &successor_c)
            .unwrap_err()
            .contains("belongs to another session lineage")
    );

    // Adopting with the authenticated holder lineage succeeds across
    // DetachedSameBoot/Live and resume_hint/transcript_path differences, and
    // preserves the agent's dynamically learned resume_hint and transcript_path.
    assert!(
        registry
            .adopt_authenticated_agent_session(std::slice::from_ref(&holder_source), &successor_c)
            .unwrap()
    );
    assert_eq!(
        registry.checked_agent_authority_source(&token).unwrap(),
        Some(successor_c.clone())
    );
    let adopted_agent = registry.agent(accepted.agent.id).unwrap().session.unwrap();
    let HostedSession::Terminal(adopted_terminal) = adopted_agent else {
        panic!("expected terminal session");
    };
    assert_eq!(adopted_terminal.continuity, detached("daemon-c"));
    assert_eq!(adopted_terminal.resume_hint, learned_hint);
    assert_eq!(
        adopted_terminal.transcript_path,
        Some(directory.path().join("agent.log"))
    );

    // Repeating with the same successor is idempotent.
    assert!(
        !registry
            .adopt_authenticated_agent_session(std::slice::from_ref(&holder_source), &successor_c)
            .unwrap()
    );

    // A newer non-default resume_hint on the successor replaces the older hint.
    let newer_hint = Some("claude --resume newer-conversation".to_owned());
    let successor_newer =
        HostedSession::Terminal(terminal(detached("daemon-c2"), newer_hint.clone(), None));
    assert!(
        registry
            .adopt_authenticated_agent_session(
                std::slice::from_ref(&successor_c),
                &successor_newer,
            )
            .unwrap()
    );
    let HostedSession::Terminal(adopted_newer) =
        registry.agent(accepted.agent.id).unwrap().session.unwrap()
    else {
        panic!("expected terminal session");
    };
    assert_eq!(adopted_newer.resume_hint, newer_hint);
    assert_eq!(
        adopted_newer.transcript_path,
        Some(directory.path().join("agent.log"))
    );

    // A proofless stored authority row can never match a live holder.
    registry
        .db
        .execute(
            "UPDATE agent_authorities SET source = ?2 WHERE session_id = ?1",
            params![id.to_string(), encode(&relaunch_successor).unwrap()],
        )
        .unwrap();
    let successor_d = HostedSession::Terminal(terminal(detached("daemon-d"), None, None));
    assert!(
        registry
            .adopt_authenticated_agent_session(
                std::slice::from_ref(&successor_newer),
                &successor_d,
            )
            .unwrap_err()
            .contains("belongs to another session lineage")
    );
}

/// An agent's recorded spec names the account chosen for it whether or not
/// anybody asked for one. Only the request that created it tells.
#[test]
fn an_agent_is_held_to_an_account_only_by_the_request_that_named_it() {
    let (mut registry, _directory, request) = fixture();
    let Destination::New(asked) = &request.destination else {
        unreachable!()
    };
    let account = Account::system(asked.provider).id();
    let chosen = Spec {
        account: Some(account.clone()),
        ..asked.clone()
    };
    let routed = registry
        .submit_agent_with_spec(
            &Origin::User,
            &request,
            Selection {
                spec: Some(&chosen),
                ..Default::default()
            },
            None,
            1,
        )
        .unwrap()
        .agent;
    registry
        .submit_agent(&Origin::User, &follow_up(routed.id, "after"), 2)
        .unwrap();
    assert_eq!(routed.spec.account, Some(account));
    assert_eq!(registry.agent_hold(&routed).unwrap(), Some(Hold::Preferred));

    let named = Submit {
        destination: Destination::New(chosen),
        idempotency_key: "named".into(),
        ..request
    };
    let named = registry
        .submit_agent(&Origin::User, &named, 3)
        .unwrap()
        .agent;
    assert_eq!(registry.agent_hold(&named).unwrap(), Some(Hold::Pinned));

    // An automation is saved with an account whoever chose it.
    let automation = Agent {
        origin: Origin::Automation {
            id: uuid::Uuid::new_v4(),
        },
        ..named
    };
    assert_eq!(registry.agent_hold(&automation).unwrap(), None);
}

/// The process that takes an agent's conversation over may run on another
/// account. One that says nothing of its account leaves what is recorded.
#[test]
fn an_agent_is_recorded_on_the_account_its_conversation_moved_to() {
    let (mut registry, _directory, request) = fixture();
    let (accepted, source) = agent_in_a_turn(&mut registry, &request);
    let HostedSession::Chat(chat) = &source else {
        unreachable!()
    };
    let account = Account::linked(
        Provider::Claude,
        uuid::Uuid::new_v4(),
        "/accounts/other".into(),
    )
    .id();
    let mut previous = chat.clone();
    for (at, moved_to) in [(3, Some(account.clone())), (4, None)] {
        registry
            .stop_agent_process(&HostedSession::Chat(previous.clone()), at)
            .unwrap();
        let mut successor = previous.clone();
        successor.id = TerminalId::new();
        assert!(
            registry
                .adopt_successor(&previous, &successor, moved_to)
                .unwrap()
        );
        let agent = registry.agent(accepted.agent.id).unwrap();
        assert_eq!(agent.session, Some(HostedSession::Chat(successor.clone())));
        assert_eq!(agent.spec.account, Some(account.clone()));
        previous = successor;
    }
}

/// What the usage counts are named and dated by reads two layouts of saved
/// chats by their column and field names.
#[test]
fn conversations_ran_names_open_panes_and_dates_agents() {
    use crate::host::model::usage::Ran;
    use crate::workspace_model::views::Scope;
    let (mut registry, _directory, mut request) = fixture();
    request.name = Some("reviewer".into());
    let accepted = registry.submit_agent(&Origin::User, &request, 7).unwrap();
    let agent = source();
    registry
        .bind_agent(accepted.agent.id, None, agent.clone())
        .unwrap();
    registry
        .db
        .execute("UPDATE agents SET closed = 1", [])
        .unwrap();
    let (HostedSession::Chat(agent), HostedSession::Chat(open)) = (agent, source()) else {
        unreachable!()
    };
    let mut fresh = open.clone();
    fresh.launch.session_id = None;
    let mut named = chat_pane(crate::model::CardId::new(), &open);
    named.user_title = Some("Checkout".into());
    named.agent_title = Some("Payments".into());
    registry
        .apply(&ModelEdit::SeedView {
            scope: Scope::Channel(accepted.agent.channel().unwrap()),
            panes: vec![named, chat_pane(crate::model::CardId::new(), &fresh)],
            closed: vec![],
        })
        .unwrap();
    assert_eq!(
        registry.conversations_ran().unwrap(),
        [
            Ran {
                provider: Provider::Claude,
                session: open.launch.session_id.unwrap(),
                title: Some("Checkout".into()),
                created_ms: None,
            },
            Ran {
                provider: Provider::Claude,
                session: agent.launch.session_id.unwrap(),
                title: Some("reviewer".into()),
                created_ms: Some(7),
            },
        ]
    );
}

/// Every place a Claude chat may have run in is found, however many agents
/// came after it, and also where the project is closed or has no agent.
#[test]
fn claude_directories_reach_past_the_newest_agents() {
    use crate::workspace_model::views::Scope;
    let (mut registry, directory, mut request) = fixture();
    let project = directory.path().to_owned();
    let old = project.join("old");
    std::fs::create_dir(&old).unwrap();
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.target.directory = old.clone();
    let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    registry
        .db
        .execute(
            "WITH RECURSIVE newer(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM newer WHERE n < 1100)
             INSERT INTO agents(id, origin, record, closed)
             SELECT 'newer-' || n, origin,
                 json_set(record, '$.spec.target.directory', iif(n % 2, '/newer', '/codex'),
                     '$.spec.provider', iif(n % 2, 'Claude', 'Codex')), 1
             FROM newer, agents",
            [],
        )
        .unwrap();
    let closed = directory.path().join("closed");
    std::fs::create_dir(&closed).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: closed.clone(),
            name: "Closed".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    registry
        .apply(&ModelEdit::CloseProject {
            repository: closed.clone(),
        })
        .unwrap();
    let HostedSession::Chat(open) = source() else {
        unreachable!()
    };
    registry
        .apply(&ModelEdit::SeedView {
            scope: Scope::Channel(accepted.agent.channel().unwrap()),
            panes: vec![chat_pane(crate::model::CardId::new(), &open)],
            closed: vec![],
        })
        .unwrap();
    assert_eq!(
        registry.claude_directories().unwrap(),
        BTreeSet::from([project, old, closed, "/newer".into(), "/fixture".into()])
    );
}

/// `request` as one that goes on with `conversation` from the provider's
/// history, under `key`.
fn going_on(request: &Submit, conversation: &str, key: &str) -> Submit {
    let Destination::New(spec) = &request.destination else {
        unreachable!()
    };
    Submit {
        destination: Destination::Saved(
            crate::agent_execution::Spec {
                account: Some(crate::account::Account::system(Provider::Claude).id()),
                ..spec.clone()
            },
            crate::agent_execution::Saved {
                conversation: conversation.into(),
                transcript: "/fixture/conversation.jsonl".into(),
                title: None,
            },
        ),
        idempotency_key: key.into(),
        ..request.clone()
    }
}

/// A conversation gone on with keeps its own title in the window and in every
/// listing, rather than being headed by the message that goes on with it.
#[test]
fn an_agent_going_on_with_a_saved_conversation_is_named_by_its_title() {
    for (title, named) in [
        (Some("Quarterly revenue report"), "Quarterly revenue report"),
        (None, "Round the totals"),
        (Some(" "), "Round the totals"),
    ] {
        let (mut registry, _directory, mut request) = fixture();
        request.prompt = "Round the totals".into();
        let mut request = going_on(&request, "a-conversation", "the phone");
        let Destination::Saved(_, saved) = &mut request.destination else {
            unreachable!()
        };
        saved.title = title.map(str::to_owned);
        let agent = registry
            .submit_agent(&Origin::User, &request, 1)
            .unwrap()
            .agent
            .id;
        let session = source();
        registry.reserve_agent_launch(agent, &session).unwrap();
        registry.bind_agent(agent, None, session.clone()).unwrap();
        assert_eq!(registry.agent_labels().unwrap(), [(agent, named.into())]);
        assert_eq!(
            registry.saved_names(session.id()).unwrap().name(None),
            Some(named.into())
        );
        // What its provider has since said it is about comes first.
        assert_eq!(
            registry
                .saved_names(session.id())
                .unwrap()
                .name(Some("Totals of the revenue report")),
            Some("Totals of the revenue report".into())
        );
    }
}

/// Agents given one brief are told apart by what each one's provider says it
/// is about, after the name it was started with.
#[test]
fn a_named_agents_chat_is_called_by_its_name_and_its_own_title() {
    let (mut registry, _directory, mut request) = fixture();
    request.prompt = "Read first: /srv/briefs/gate.md".into();
    request.name = Some("gate-47".into());
    let agent = registry
        .submit_agent(&Origin::User, &request, 1)
        .unwrap()
        .agent
        .id;
    let session = source();
    registry.reserve_agent_launch(agent, &session).unwrap();
    registry.bind_agent(agent, None, session.clone()).unwrap();
    assert_eq!(
        registry.agent_labels().unwrap(),
        [(agent, "gate-47".to_owned())]
    );
    let saved = registry.saved_names(session.id()).unwrap();
    for (conversation, name) in [
        (None, "gate-47"),
        (Some("Read first: /srv/briefs/gate.md"), "gate-47"),
        (
            Some("Landing of pull request 12"),
            "gate-47 · Landing of pull request 12",
        ),
    ] {
        assert_eq!(saved.name(conversation).as_deref(), Some(name));
    }
}

/// An agent's terminal goes by its label in the window, and so everywhere,
/// though the agent has a chat as well.
#[test]
fn an_agent_shown_in_a_terminal_keeps_its_label() {
    let (mut registry, _directory, accepted, pane) = console_pane_fixture();
    let session = registry.agent(accepted.agent.id).unwrap().session.unwrap();
    let (_, label) = registry.agent_labels().unwrap().remove(0);
    let named = |registry: &Registry| {
        registry
            .saved_names(session.id())
            .unwrap()
            .name(Some("Landing of pull request 12"))
    };
    assert_eq!(named(&registry).as_ref(), Some(&label));
    registry
        .apply(&ModelEdit::SeedView {
            scope: crate::workspace_model::views::Scope::Channel(accepted.agent.channel().unwrap()),
            panes: vec![pane],
            closed: vec![],
        })
        .unwrap();
    assert_eq!(named(&registry), Some(label));
}

/// Shows `conversation` in a terminal pane of the channel `agent` works in,
/// whose provider has stopped.
fn show_in_a_stopped_terminal(registry: &mut Registry, agent: &Agent, conversation: &str) {
    use crate::{
        model::{CardId, CardKind, LaunchRecipe, TerminalContinuity, TerminalSession},
        workspace_model::views::{Pane, Scope},
    };
    let recipe = LaunchRecipe {
        program: "claude".into(),
        arguments: vec!["--resume".into(), conversation.into()],
        working_directory: "/fixture".into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    registry
        .apply(&ModelEdit::SeedView {
            scope: Scope::Channel(agent.channel().unwrap()),
            panes: vec![Pane {
                id: CardId::new(),
                title: "claude".into(),
                user_title: None,
                agent_title: None,
                pending_terminal_start: false,
                width_fraction: 0.5,
                kind: CardKind::Terminal(TerminalSession {
                    id: crate::model::TerminalId::new(),
                    owned_codex_listener: None,
                    recovery_origin: None,
                    predecessor: None,
                    launch: recipe.clone(),
                    transcript_path: None,
                    resume_hint: None,
                    continuity: TerminalContinuity::RelaunchAvailable {
                        recipe,
                        last_exit: None,
                    },
                }),
                scope: None,
            }],
            closed: vec![],
        })
        .unwrap();
}

#[test]
fn two_devices_cannot_both_go_on_with_a_saved_conversation() {
    let (mut registry, _directory, request) = fixture();
    let conversation = uuid::Uuid::new_v4().to_string();
    let first = going_on(&request, &conversation, "the phone");
    let accepted = registry.submit_agent(&Origin::User, &first, 1).unwrap();
    // The first has no session yet; the second is refused all the same.
    let second = going_on(&request, &conversation, "the tablet");
    let refused = registry
        .submit_agent(&Origin::User, &second, 2)
        .unwrap_err();
    assert!(refused.to_string().contains("already open"), "{refused}");
    let other = going_on(&request, &uuid::Uuid::new_v4().to_string(), "another");
    registry.submit_agent(&Origin::User, &other, 3).unwrap();

    // What became of each request can be read by its key alone.
    let found = registry
        .submitted(&Origin::User, "the phone")
        .unwrap()
        .unwrap();
    assert_eq!(found.request, first);
    assert_eq!(found.accepted.agent.id, accepted.agent.id);
    assert_eq!(
        registry.submitted(&Origin::User, "the tablet").unwrap(),
        None
    );
}

#[test]
fn a_saved_conversation_open_in_a_terminal_is_not_gone_on_with_elsewhere() {
    let (mut registry, _directory, request) = fixture();
    let conversation = uuid::Uuid::new_v4().to_string();
    let accepted = registry
        .submit_agent(
            &Origin::User,
            &going_on(&request, &conversation, "accepted"),
            1,
        )
        .unwrap();
    // A window opened it between the acceptance and the launch.
    show_in_a_stopped_terminal(&mut registry, &accepted.agent, &conversation);
    let refused = registry
        .reserve_agent_launch(accepted.agent.id, &source())
        .unwrap_err();
    assert!(refused.contains("already open"), "{refused}");

    let (mut registry, _directory, request) = fixture();
    let beside = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    show_in_a_stopped_terminal(&mut registry, &beside.agent, &conversation);
    let refused = registry
        .submit_agent(&Origin::User, &going_on(&request, &conversation, "late"), 2)
        .unwrap_err();
    assert!(refused.to_string().contains("already open"), "{refused}");
}

/// An older daemon reads an agent started on a saved conversation as a new
/// agent, with its conversation where a newer one finds it again. The prompt
/// it hadn't sent ends, as it would start an empty conversation there; one of
/// an agent that has its session goes on.
#[test]
fn downgrading_keeps_agents_on_saved_conversations_readable() {
    let (mut registry, directory, request) = fixture();
    let conversation = uuid::Uuid::new_v4().to_string();
    let unsent = going_on(&request, &conversation, "unsent");
    let waiting = registry.submit_agent(&Origin::User, &unsent, 1).unwrap();
    let bound = going_on(&request, &uuid::Uuid::new_v4().to_string(), "bound");
    let open = registry.submit_agent(&Origin::User, &bound, 2).unwrap();
    let session = source();
    registry
        .reserve_agent_launch(open.agent.id, &session)
        .unwrap();
    registry.bind_agent(open.agent.id, None, session).unwrap();
    drop(registry);

    let path = directory.path().join("model.sqlite3");
    assert_eq!(
        super::super::schema::downgrade(&path, 67).unwrap(),
        Some(super::super::SCHEMA_VERSION)
    );
    let db = Connection::open(&path).unwrap();
    for (run, request) in [(waiting.run.id, &unsent), (open.run.id, &bound)] {
        let stored: String = db
            .query_row(
                "SELECT request FROM agent_runs WHERE id = ?1",
                [run.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        // What an older daemon reads, which has no other destinations.
        let older: Submit = decode(&stored).unwrap();
        assert_eq!(
            older.destination,
            Destination::New(request.destination.launch().unwrap().clone())
        );
    }
    drop(db);

    let registry = Registry::at(&path).unwrap();
    assert_eq!(registry.agent_request(waiting.run.id).unwrap(), unsent);
    assert_eq!(registry.agent_request(open.run.id).unwrap(), bound);
    let ended = registry.agent_run(waiting.run.id).unwrap();
    assert_eq!(ended.state, State::Cancelled);
    assert_eq!(ended.revision, waiting.run.revision + 1);
    assert!(ended.finished_ms.is_some());
    assert!(ended.result.diagnostic.unwrap().contains("wasn't sent"));
    assert_eq!(registry.agent_run(open.run.id).unwrap(), open.run);
}

#[test]
fn an_agent_whose_first_launch_failed_still_goes_on_with_its_conversation() {
    let (mut registry, _directory, request) = fixture();
    let conversation = uuid::Uuid::new_v4().to_string();
    let accepted = registry
        .submit_agent(&Origin::User, &going_on(&request, &conversation, "one"), 1)
        .unwrap();
    registry
        .update_agent_run(
            accepted.run.id,
            accepted.run.revision,
            Update::Finished {
                state: State::Failed,
                result: ResultSummary::default(),
            },
            2,
        )
        .unwrap();
    let follow_up = Submit {
        name: None,
        destination: Destination::Existing(accepted.agent.id),
        prompt: "Try again".into(),
        idempotency_key: "two".into(),
    };
    registry.submit_agent(&Origin::User, &follow_up, 3).unwrap();
    let saved = registry
        .agent_saved_conversation(accepted.agent.id)
        .unwrap()
        .unwrap();
    assert_eq!(saved.conversation, conversation);
    // Its own launch isn't in the way of itself.
    registry
        .reserve_agent_launch(accepted.agent.id, &source())
        .unwrap();
}

#[test]
fn pre_launch_with_reserved_launch_and_authority_retracts_cleanly_and_blocks_stale_cas() {
    let (mut registry, _directory, request) = fixture();
    let old_proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("old"),
    };
    let new_proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("new"),
    };
    let accepted = registry.submit_agent(&Origin::User, &request, 10).unwrap();
    let mut claim = registry
        .claim_agent_dispatch_staged(&accepted, &old_proof, 11)
        .unwrap()
        .expect("staged claim");
    let mut launch = source();
    if let HostedSession::Chat(chat) = &mut launch {
        chat.proof = Some(old_proof.clone());
    }
    assert_eq!(
        registry
            .reserve_agent_launch_for_claim(
                accepted.agent.id,
                accepted.run.id,
                &mut claim,
                &launch,
            )
            .unwrap(),
        ClaimCas::Applied
    );
    assert_eq!(claim.stage, ClaimStage::PreLaunch);
    assert_eq!(claim.session_id, Some(launch.id()));
    let authority = registry.fresh_agent_authority(&launch).unwrap();
    assert!(
        registry
            .checked_agent_authority_source(&authority)
            .unwrap()
            .is_some()
    );
    assert_eq!(
        registry.session_lineage(launch.id()).unwrap(),
        Some(Lineage(launch.id()))
    );

    registry
        .interrupt_unproven_agent_runs_except(
            20,
            &Retained {
                current_proof: Some(new_proof.clone()),
                allow_claim_recovery: true,
                holder_scan_ok: true,
                ..Retained::default()
            },
        )
        .unwrap();

    let run = registry.agent_run(accepted.run.id).unwrap();
    assert_eq!(run.state, State::Accepted);
    assert_eq!(run.revision, accepted.run.revision + 1);
    assert!(registry.agent_run_is_queued(accepted.run.id).unwrap());
    assert!(
        registry
            .pending_agent_launch(accepted.agent.id)
            .unwrap()
            .is_none()
    );
    assert!(
        registry.checked_agent_authority_source(&authority).is_err(),
        "stale pre-launch authority must be retired"
    );
    assert_eq!(
        registry.session_lineage(launch.id()).unwrap(),
        Some(Lineage(launch.id())),
        "session_lineages must be preserved"
    );
    assert_eq!(
        registry
            .mark_agent_launch_spawning(accepted.agent.id, accepted.run.id, &mut claim)
            .unwrap(),
        ClaimCas::Superseded
    );

    let reclaimed = Accepted {
        agent: registry.agent(accepted.agent.id).unwrap(),
        run,
        created: true,
    };
    let next_claim = registry
        .claim_agent_dispatch_staged(&reclaimed, &new_proof, 25)
        .unwrap()
        .expect("new daemon can claim retracted run");
    assert_eq!(next_claim.stage, ClaimStage::PreLaunch);
    assert_eq!(next_claim.session_id, None);
}

#[test]
fn pre_launch_refuses_retraction_when_disk_holder_or_ownership_exists_or_scan_failed() {
    let old_proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("old"),
    };
    let new_proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("new"),
    };
    let prepare = |registry: &mut Registry, request: &Submit, key: &str| {
        let mut req = request.clone();
        req.idempotency_key = key.into();
        let accepted = registry.submit_agent(&Origin::User, &req, 10).unwrap();
        let mut claim = registry
            .claim_agent_dispatch_staged(&accepted, &old_proof, 11)
            .unwrap()
            .unwrap();
        let mut launch = source();
        if let HostedSession::Chat(chat) = &mut launch {
            chat.proof = Some(old_proof.clone());
            chat.native_continuity =
                crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
            chat.launch.session_id = None;
        }
        assert_eq!(
            registry
                .reserve_agent_launch_for_claim(
                    accepted.agent.id,
                    accepted.run.id,
                    &mut claim,
                    &launch,
                )
                .unwrap(),
            ClaimCas::Applied
        );
        (accepted, launch)
    };

    // Case A: holder_scan_ok == false -> fail closed.
    {
        let (mut registry, _dir, request) = fixture();
        let (accepted, _launch) = prepare(&mut registry, &request, "scan-failed");
        registry
            .interrupt_unproven_agent_runs_except(
                20,
                &Retained {
                    current_proof: Some(new_proof.clone()),
                    allow_claim_recovery: true,
                    holder_scan_ok: false,
                    ..Retained::default()
                },
            )
            .unwrap();
        assert_eq!(
            registry.agent_run(accepted.run.id).unwrap().state,
            State::Interrupted
        );
        assert!(
            registry
                .pending_agent_launch(accepted.agent.id)
                .unwrap()
                .is_some()
        );
    }

    // Case B: session ID present in occupied_sessions (raw disk holder or memory) -> fail closed.
    {
        let (mut registry, _dir, request) = fixture();
        let (accepted, launch) = prepare(&mut registry, &request, "disk-holder");
        let mut occupied = BTreeSet::new();
        occupied.insert(launch.id());
        registry
            .interrupt_unproven_agent_runs_except(
                20,
                &Retained {
                    current_proof: Some(new_proof.clone()),
                    allow_claim_recovery: true,
                    occupied_sessions: occupied,
                    holder_scan_ok: true,
                    ..Retained::default()
                },
            )
            .unwrap();
        assert_eq!(
            registry.agent_run(accepted.run.id).unwrap().state,
            State::Interrupted
        );
        assert!(
            registry
                .pending_agent_launch(accepted.agent.id)
                .unwrap()
                .is_some()
        );
    }

    // Case C: native_actor_ownerships row exists for allocation -> fail closed.
    {
        let (mut registry, _dir, request) = fixture();
        let (accepted, launch) = prepare(&mut registry, &request, "ownership-exists");
        let HostedSession::Chat(chat) = &launch else {
            unreachable!()
        };
        let owner = crate::daemon::holder_registry::Record {
            version: 4,
            build: None,
            kind: crate::daemon::holder_registry::Kind::Native,
            application: crate::instance::APPLICATION_ID.into(),
            boot: old_proof.boot_id.clone(),
            terminal: chat.id,
            holder: crate::daemon::holder_registry::Process { pid: 42, start: 1 },
            root: crate::daemon::holder_registry::Process { pid: 43, start: 2 },
        };
        registry
            .register_native_actor_ownership(Uuid::new_v4(), &owner, chat, Err("fixture"))
            .unwrap();
        registry
            .interrupt_unproven_agent_runs_except(
                20,
                &Retained {
                    current_proof: Some(new_proof.clone()),
                    allow_claim_recovery: true,
                    holder_scan_ok: true,
                    ..Retained::default()
                },
            )
            .unwrap();
        assert_eq!(
            registry.agent_run(accepted.run.id).unwrap().state,
            State::Interrupted
        );
        assert!(
            registry
                .pending_agent_launch(accepted.agent.id)
                .unwrap()
                .is_some()
        );
    }

    // Case D: allow_claim_recovery == false -> fail closed even without launch row.
    {
        let (mut registry, _dir, request) = fixture();
        let accepted = registry.submit_agent(&Origin::User, &request, 10).unwrap();
        let _claim = registry
            .claim_agent_dispatch_staged(&accepted, &old_proof, 11)
            .unwrap()
            .unwrap();
        registry
            .interrupt_unproven_agent_runs_except(
                20,
                &Retained {
                    current_proof: Some(new_proof),
                    allow_claim_recovery: false,
                    holder_scan_ok: true,
                    ..Retained::default()
                },
            )
            .unwrap();
        assert_eq!(
            registry.agent_run(accepted.run.id).unwrap().state,
            State::Interrupted
        );
    }
}

#[test]
fn spawning_binds_an_adopted_helper_and_starts_anew_only_where_none_is_left() {
    let old_proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("old"),
    };
    let new_proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("new"),
    };

    // Case 1: Claude retained actor adopted after AGENT_DISPATCH_AFTER_SPAWN_BEFORE_BIND.
    {
        let (mut registry, _dir, request) = fixture();
        let accepted = registry.submit_agent(&Origin::User, &request, 10).unwrap();
        let mut claim = registry
            .claim_agent_dispatch_staged(&accepted, &old_proof, 11)
            .unwrap()
            .unwrap();
        let mut old_launch = source();
        if let HostedSession::Chat(chat) = &mut old_launch {
            chat.proof = Some(old_proof.clone());
            chat.native_continuity =
                crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
            chat.launch.session_id = None;
        }
        assert_eq!(
            registry
                .reserve_agent_launch_for_claim(
                    accepted.agent.id,
                    accepted.run.id,
                    &mut claim,
                    &old_launch,
                )
                .unwrap(),
            ClaimCas::Applied
        );
        assert_eq!(
            registry
                .mark_agent_launch_spawning(accepted.agent.id, accepted.run.id, &mut claim)
                .unwrap(),
            ClaimCas::Applied
        );
        let mut adopted = old_launch.clone();
        if let HostedSession::Chat(chat) = &mut adopted {
            chat.proof = Some(new_proof.clone());
            chat.launch.session_id = Some(Uuid::new_v4().to_string());
        }
        registry
            .adopt_authenticated_agent_session(&[old_launch], &adopted)
            .unwrap();
        let HostedSession::Chat(adopted_chat) = &adopted else {
            unreachable!()
        };
        let owner = crate::daemon::holder_registry::Record {
            version: 4,
            build: None,
            kind: crate::daemon::holder_registry::Kind::Native,
            application: crate::instance::APPLICATION_ID.into(),
            boot: new_proof.boot_id.clone(),
            terminal: adopted_chat.id,
            holder: crate::daemon::holder_registry::Process { pid: 50, start: 1 },
            root: crate::daemon::holder_registry::Process { pid: 51, start: 2 },
        };
        let actor_id = Uuid::new_v4();
        registry
            .register_native_actor_ownership(actor_id, &owner, adopted_chat, Err("fixture"))
            .unwrap();

        registry
            .interrupt_unproven_agent_runs_except(
                20,
                &Retained {
                    current_proof: Some(new_proof.clone()),
                    allow_claim_recovery: true,
                    adopted_chats: vec![AdoptedChat {
                        session: adopted.clone(),
                        actor: Some(actor_id),
                    }],
                    holder_scan_ok: true,
                    ..Retained::default()
                },
            )
            .unwrap();

        let agent = registry.agent(accepted.agent.id).unwrap();
        assert_eq!(agent.session, Some(adopted.clone()));
        assert!(
            registry
                .pending_agent_launch(accepted.agent.id)
                .unwrap()
                .is_none()
        );
        let run = registry.agent_run(accepted.run.id).unwrap();
        assert_eq!(run.state, State::Accepted);
        assert_eq!(run.revision, accepted.run.revision + 1);
        assert!(registry.agent_run_is_queued(accepted.run.id).unwrap());
        assert_eq!(
            registry
                .bind_agent_for_claim(accepted.agent.id, accepted.run.id, &mut claim, adopted)
                .unwrap(),
            ClaimCas::Superseded
        );
    }

    // Case 2: Codex chat adopted after spawn before bind (no native_actor_ownerships row).
    {
        let (mut registry, _dir, mut request) = fixture();
        if let Destination::New(spec) = &mut request.destination {
            spec.provider = Provider::Codex;
        }
        let accepted = registry.submit_agent(&Origin::User, &request, 10).unwrap();
        let mut claim = registry
            .claim_agent_dispatch_staged(&accepted, &old_proof, 11)
            .unwrap()
            .unwrap();
        let mut old_launch = source();
        if let HostedSession::Chat(chat) = &mut old_launch {
            chat.launch.provider = Provider::Codex;
            chat.launch.recipe.program = "codex".into();
            chat.proof = Some(old_proof.clone());
            chat.native_continuity = crate::chat::NativeContinuity::Durable {
                provider_version: "0.1".into(),
            };
        }
        assert_eq!(
            registry
                .reserve_agent_launch_for_claim(
                    accepted.agent.id,
                    accepted.run.id,
                    &mut claim,
                    &old_launch,
                )
                .unwrap(),
            ClaimCas::Applied
        );
        assert_eq!(
            registry
                .mark_agent_launch_spawning(accepted.agent.id, accepted.run.id, &mut claim)
                .unwrap(),
            ClaimCas::Applied
        );
        let mut adopted = old_launch.clone();
        if let HostedSession::Chat(chat) = &mut adopted {
            chat.proof = Some(new_proof.clone());
        }
        registry
            .adopt_authenticated_agent_session(&[old_launch], &adopted)
            .unwrap();

        registry
            .interrupt_unproven_agent_runs_except(
                20,
                &Retained {
                    current_proof: Some(new_proof.clone()),
                    allow_claim_recovery: true,
                    adopted_chats: vec![AdoptedChat {
                        session: adopted.clone(),
                        actor: None,
                    }],
                    holder_scan_ok: true,
                    ..Retained::default()
                },
            )
            .unwrap();
        assert_eq!(
            registry.agent(accepted.agent.id).unwrap().session,
            Some(adopted)
        );
        assert!(registry.agent_run_is_queued(accepted.run.id).unwrap());
    }

    // Case 2b (P2-1): Pending ownership or mismatched actor UUID fails closed.
    for pending in [true, false] {
        let (mut registry, _dir, request) = fixture();
        let accepted = registry.submit_agent(&Origin::User, &request, 10).unwrap();
        let mut claim = registry
            .claim_agent_dispatch_staged(&accepted, &old_proof, 11)
            .unwrap()
            .unwrap();
        let mut old_launch = source();
        if let HostedSession::Chat(chat) = &mut old_launch {
            chat.proof = Some(old_proof.clone());
            chat.native_continuity =
                crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
            chat.launch.session_id = None;
        }
        assert_eq!(
            registry
                .reserve_agent_launch_for_claim(
                    accepted.agent.id,
                    accepted.run.id,
                    &mut claim,
                    &old_launch,
                )
                .unwrap(),
            ClaimCas::Applied
        );
        assert_eq!(
            registry
                .mark_agent_launch_spawning(accepted.agent.id, accepted.run.id, &mut claim)
                .unwrap(),
            ClaimCas::Applied
        );
        let mut adopted = old_launch.clone();
        if let HostedSession::Chat(chat) = &mut adopted {
            chat.proof = Some(new_proof.clone());
        }
        registry
            .adopt_authenticated_agent_session(&[old_launch], &adopted)
            .unwrap();
        let HostedSession::Chat(adopted_chat) = &adopted else {
            unreachable!()
        };
        let owner = crate::daemon::holder_registry::Record {
            version: 4,
            build: None,
            kind: crate::daemon::holder_registry::Kind::Native,
            application: crate::instance::APPLICATION_ID.into(),
            boot: new_proof.boot_id.clone(),
            terminal: adopted_chat.id,
            holder: crate::daemon::holder_registry::Process { pid: 60, start: 1 },
            root: crate::daemon::holder_registry::Process { pid: 61, start: 2 },
        };
        let registered_actor = Uuid::new_v4();
        let advertised_actor = if pending {
            registry
                .register_pending_native_actor_ownership(
                    registered_actor,
                    &owner,
                    adopted_chat,
                    Err("fixture"),
                )
                .unwrap();
            registered_actor
        } else {
            registry
                .register_native_actor_ownership(
                    registered_actor,
                    &owner,
                    adopted_chat,
                    Err("fixture"),
                )
                .unwrap();
            Uuid::new_v4()
        };
        registry
            .interrupt_unproven_agent_runs_except(
                20,
                &Retained {
                    current_proof: Some(new_proof.clone()),
                    allow_claim_recovery: true,
                    adopted_chats: vec![AdoptedChat {
                        session: adopted,
                        actor: Some(advertised_actor),
                    }],
                    holder_scan_ok: true,
                    ..Retained::default()
                },
            )
            .unwrap();
        assert_eq!(
            registry.agent_run(accepted.run.id).unwrap().state,
            State::Interrupted
        );
        assert!(registry.agent(accepted.agent.id).unwrap().session.is_none());
    }

    // Case 3: With no helper adopted, the run goes back to its queue where
    // nothing is left of the launch. It stays Interrupted, and its launch
    // recorded, where a helper may be left or Codex can't say.
    for (left, provider, goes_on) in [
        ("nothing", Provider::Claude, true),
        ("a helper on disk", Provider::Claude, false),
        ("a helper on its way back", Provider::Claude, false),
        ("an unreadable folder", Provider::Claude, false),
        ("an owned helper", Provider::Claude, false),
        ("nothing", Provider::Codex, false),
    ] {
        let (mut registry, _dir, mut request) = fixture();
        if let Destination::New(spec) = &mut request.destination {
            spec.provider = provider;
        }
        let accepted = registry.submit_agent(&Origin::User, &request, 10).unwrap();
        let mut claim = registry
            .claim_agent_dispatch_staged(&accepted, &old_proof, 11)
            .unwrap()
            .unwrap();
        let mut old_launch = source();
        if let HostedSession::Chat(chat) = &mut old_launch {
            chat.launch.provider = provider;
            chat.proof = Some(old_proof.clone());
        }
        assert_eq!(
            registry
                .reserve_agent_launch_for_claim(
                    accepted.agent.id,
                    accepted.run.id,
                    &mut claim,
                    &old_launch,
                )
                .unwrap(),
            ClaimCas::Applied
        );
        assert_eq!(
            registry
                .mark_agent_launch_spawning(accepted.agent.id, accepted.run.id, &mut claim)
                .unwrap(),
            ClaimCas::Applied
        );
        let mut retained = Retained {
            current_proof: Some(new_proof.clone()),
            allow_claim_recovery: true,
            holder_scan_ok: left != "an unreadable folder",
            ..Retained::default()
        };
        let launched = BTreeSet::from([old_launch.id()]);
        match left {
            "a helper on disk" => retained.occupied_sessions = launched,
            "a helper on its way back" => retained.returning = launched,
            "an owned helper" => {
                let HostedSession::Chat(mut chat) = old_launch.clone() else {
                    unreachable!()
                };
                chat.native_continuity =
                    crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
                let owner = crate::daemon::holder_registry::Record {
                    version: 4,
                    build: None,
                    kind: crate::daemon::holder_registry::Kind::Native,
                    application: crate::instance::APPLICATION_ID.into(),
                    boot: old_proof.boot_id.clone(),
                    terminal: chat.id,
                    holder: crate::daemon::holder_registry::Process { pid: 50, start: 1 },
                    root: crate::daemon::holder_registry::Process { pid: 51, start: 2 },
                };
                registry
                    .register_pending_native_actor_ownership(
                        Uuid::new_v4(),
                        &owner,
                        &chat,
                        Err("fixture"),
                    )
                    .unwrap();
            }
            _ => {}
        }
        registry
            .interrupt_unproven_agent_runs_except(20, &retained)
            .unwrap();
        let run = registry.agent_run(accepted.run.id).unwrap();
        let expected = if goes_on {
            State::Accepted
        } else {
            State::Interrupted
        };
        assert_eq!(run.state, expected, "{left}, {provider:?}");
        assert_eq!(
            registry.agent_run_is_queued(accepted.run.id).unwrap(),
            goes_on,
            "{left}, {provider:?}"
        );
        assert!(registry.agent(accepted.agent.id).unwrap().session.is_none());
        assert_eq!(
            registry
                .pending_agent_launch(accepted.agent.id)
                .unwrap()
                .is_none(),
            goes_on,
            "{left}, {provider:?}"
        );
        // The daemon that ended can't go on with a run that was taken back.
        assert_eq!(
            registry
                .bind_agent_for_claim(accepted.agent.id, accepted.run.id, &mut claim, old_launch)
                .unwrap(),
            ClaimCas::Superseded
        );
    }

    // Case 4: Bad placement (deleted channel) falls through to Interrupted
    // instead of returning Err and aborting startup for sibling agents.
    {
        let (mut registry, _dir, mut request) = fixture();
        if let Destination::New(spec) = &mut request.destination {
            spec.provider = Provider::Codex;
        }
        let bad = registry.submit_agent(&Origin::User, &request, 10).unwrap();
        let mut bad_claim = registry
            .claim_agent_dispatch_staged(&bad, &old_proof, 11)
            .unwrap()
            .unwrap();
        let mut bad_launch = source();
        if let HostedSession::Chat(chat) = &mut bad_launch {
            chat.launch.provider = Provider::Codex;
            chat.launch.recipe.program = "codex".into();
            chat.proof = Some(old_proof.clone());
        }
        assert_eq!(
            registry
                .reserve_agent_launch_for_claim(
                    bad.agent.id,
                    bad.run.id,
                    &mut bad_claim,
                    &bad_launch,
                )
                .unwrap(),
            ClaimCas::Applied
        );
        assert_eq!(
            registry
                .mark_agent_launch_spawning(bad.agent.id, bad.run.id, &mut bad_claim)
                .unwrap(),
            ClaimCas::Applied
        );
        let mut bad_adopted = bad_launch.clone();
        if let HostedSession::Chat(chat) = &mut bad_adopted {
            chat.proof = Some(new_proof.clone());
        }
        registry
            .adopt_authenticated_agent_session(&[bad_launch], &bad_adopted)
            .unwrap();
        let removed_channel = bad.agent.channel().unwrap();
        registry
            .apply(&ModelEdit::DeleteChannel {
                id: removed_channel,
            })
            .unwrap();

        // Sibling healthy PreLaunch agent in the same registry still recovers.
        request.idempotency_key = "healthy-sibling".into();
        let healthy = registry.submit_agent(&Origin::User, &request, 12).unwrap();
        let _healthy_claim = registry
            .claim_agent_dispatch_staged(&healthy, &old_proof, 13)
            .unwrap()
            .unwrap();

        registry
            .interrupt_unproven_agent_runs_except(
                20,
                &Retained {
                    current_proof: Some(new_proof),
                    allow_claim_recovery: true,
                    adopted_chats: vec![AdoptedChat {
                        session: bad_adopted,
                        actor: None,
                    }],
                    holder_scan_ok: true,
                    ..Retained::default()
                },
            )
            .unwrap();
        assert_eq!(
            registry.agent_run(bad.run.id).unwrap().state,
            State::Interrupted
        );
        assert!(registry.agent(bad.agent.id).unwrap().session.is_none());
        assert!(
            registry
                .pending_agent_launch(bad.agent.id)
                .unwrap()
                .is_some()
        );
        assert!(registry.agent_run_is_queued(healthy.run.id).unwrap());
    }
}

#[test]
fn pre_send_retracts_on_adopted_helper_and_fails_closed_on_same_boot_dead_provider_or_after_commit_send()
 {
    let old_proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot-1"),
        host_incarnation: HostIncarnation::new("old"),
    };
    let same_boot_new_proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot-1"),
        host_incarnation: HostIncarnation::new("new"),
    };
    let reboot_proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot-2"),
        host_incarnation: HostIncarnation::new("after-reboot"),
    };

    let (mut registry, _dir, request) = fixture();
    let initial = registry.submit_agent(&Origin::User, &request, 10).unwrap();
    let mut session = source();
    if let HostedSession::Chat(chat) = &mut session {
        chat.proof = Some(old_proof.clone());
    }
    registry
        .bind_agent(initial.agent.id, None, session.clone())
        .unwrap();
    let started = registry
        .update_agent_run(
            initial.run.id,
            initial.run.revision,
            Update::Started {
                provider_key: "first-turn".into(),
            },
            11,
        )
        .unwrap();
    registry
        .update_agent_run(
            started.id,
            started.revision,
            Update::Finished {
                state: State::Succeeded,
                result: ResultSummary::default(),
            },
            12,
        )
        .unwrap();

    // 1. Existing-chat `agent send` with adopted helper retracts cleanly.
    let send = registry
        .submit_agent(&Origin::User, &follow_up(initial.agent.id, "send-1"), 20)
        .unwrap();
    let send_claim = registry
        .claim_agent_dispatch_staged(&send, &old_proof, 21)
        .unwrap()
        .expect("pre-send claim");
    assert_eq!(send_claim.stage, ClaimStage::PreSend);
    assert_eq!(send_claim.session_id, Some(session.id()));
    let mut adopted_same_boot = session.clone();
    if let HostedSession::Chat(chat) = &mut adopted_same_boot {
        chat.proof = Some(same_boot_new_proof.clone());
    }
    registry
        .interrupt_unproven_agent_runs_except(
            22,
            &Retained {
                current_proof: Some(same_boot_new_proof.clone()),
                allow_claim_recovery: true,
                adopted_chats: vec![AdoptedChat {
                    session: adopted_same_boot.clone(),
                    actor: None,
                }],
                holder_scan_ok: true,
                ..Retained::default()
            },
        )
        .unwrap();
    assert!(registry.agent_run_is_queued(send.run.id).unwrap());

    // P0-4: stale claim cannot release newer daemon's claim, and legacy
    // release_agent_dispatch strips $.pre_launch_claim cleanly.
    let send_reloaded = Accepted {
        agent: registry.agent(initial.agent.id).unwrap(),
        run: registry.agent_run(send.run.id).unwrap(),
        created: true,
    };
    let next_claim = registry
        .claim_agent_dispatch_staged(&send_reloaded, &same_boot_new_proof, 23)
        .unwrap()
        .expect("re-claimed by new daemon");
    assert!(
        !registry
            .release_agent_dispatch_for_claim(send.run.id, Some(&send_claim))
            .unwrap()
    );
    assert!(!registry.agent_run_is_queued(send.run.id).unwrap());
    assert!(registry.release_agent_dispatch(send.run.id).unwrap());
    assert!(registry.agent_run_is_queued(send.run.id).unwrap());
    // Legacy claim after release must stay unmarked and fail closed on restart.
    assert!(registry.claim_agent_dispatch(&send_reloaded, 24).unwrap());
    assert_eq!(
        registry
            .validate_pre_send_claim(send.run.id, &next_claim)
            .unwrap(),
        ClaimCas::Superseded
    );
    // Finish send-1 so mailbox run can be tested next.
    let finished_send = registry
        .update_agent_run(
            send_reloaded.run.id,
            send_reloaded.run.revision,
            Update::Finished {
                state: State::Cancelled,
                result: ResultSummary::default(),
            },
            25,
        )
        .unwrap();
    assert_eq!(finished_send.state, State::Cancelled);

    // 2. Existing-chat `mailbox::to_agent` message run retracts when helper is adopted.
    let agent = registry.agent(initial.agent.id).unwrap();
    let (_mail, mail_accepted) = message_run(&mut registry, &agent, &session, 30);
    let _mail_claim = registry
        .claim_agent_dispatch_staged(&mail_accepted, &old_proof, 31)
        .unwrap()
        .expect("pre-send mail claim");
    registry
        .interrupt_unproven_agent_runs_except(
            32,
            &Retained {
                current_proof: Some(same_boot_new_proof.clone()),
                allow_claim_recovery: true,
                adopted_chats: vec![AdoptedChat {
                    session: adopted_same_boot.clone(),
                    actor: None,
                }],
                holder_scan_ok: true,
                ..Retained::default()
            },
        )
        .unwrap();
    assert!(registry.agent_run_is_queued(mail_accepted.run.id).unwrap());

    // 3. Cross-boot resumable (different boot_id, session_id present, no console) retracts.
    let mail_reloaded = Accepted {
        agent: registry.agent(initial.agent.id).unwrap(),
        run: registry.agent_run(mail_accepted.run.id).unwrap(),
        created: true,
    };
    let _cross_boot_claim = registry
        .claim_agent_dispatch_staged(&mail_reloaded, &old_proof, 33)
        .unwrap()
        .unwrap();
    registry
        .interrupt_unproven_agent_runs_except(
            34,
            &Retained {
                current_proof: Some(reboot_proof),
                allow_claim_recovery: true,
                holder_scan_ok: true,
                ..Retained::default()
            },
        )
        .unwrap();
    assert!(registry.agent_run_is_queued(mail_accepted.run.id).unwrap());

    // 4. P0-1: Same-boot dead provider (NOT in adopted_chats) fails closed to Interrupted.
    let mail_same_boot = Accepted {
        agent: registry.agent(initial.agent.id).unwrap(),
        run: registry.agent_run(mail_accepted.run.id).unwrap(),
        created: true,
    };
    let _dead_claim = registry
        .claim_agent_dispatch_staged(&mail_same_boot, &old_proof, 35)
        .unwrap()
        .unwrap();
    registry
        .interrupt_unproven_agent_runs_except(
            36,
            &Retained {
                current_proof: Some(same_boot_new_proof.clone()),
                allow_claim_recovery: true,
                adopted_chats: Vec::new(),
                holder_scan_ok: true,
                ..Retained::default()
            },
        )
        .unwrap();
    assert_eq!(
        registry.agent_run(mail_accepted.run.id).unwrap().state,
        State::Interrupted
    );

    // 5. After commit_agent_send, restart fails closed even when helper is adopted.
    let after_commit = registry
        .submit_agent_with_spec(
            &Origin::User,
            &follow_up(initial.agent.id, "after-commit"),
            Selection::default(),
            Some(mail_accepted.run.id),
            40,
        )
        .unwrap();
    let commit_claim = registry
        .claim_agent_dispatch_staged(&after_commit, &old_proof, 41)
        .unwrap()
        .unwrap();
    assert_eq!(
        registry
            .commit_agent_send(after_commit.run.id, &commit_claim)
            .unwrap(),
        ClaimCas::Applied
    );
    registry
        .interrupt_unproven_agent_runs_except(
            42,
            &Retained {
                current_proof: Some(same_boot_new_proof),
                allow_claim_recovery: true,
                adopted_chats: vec![AdoptedChat {
                    session: adopted_same_boot,
                    actor: None,
                }],
                holder_scan_ok: true,
                ..Retained::default()
            },
        )
        .unwrap();
    assert_eq!(
        registry.agent_run(after_commit.run.id).unwrap().state,
        State::Interrupted
    );
}

#[test]
fn a_schedules_run_cut_before_its_chat_began_goes_on_and_keeps_the_schedule_on() {
    let (mut registry, _directory, request) = fixture();
    let Destination::New(spec) = request.destination else {
        unreachable!()
    };
    let definition = serde_json::from_value(serde_json::json!({
        "name": "Pre-launch recovery fixture",
        "prompt": "Fixture prompt",
        "agent": spec,
        "schedule": {"pattern": {"daily": {"hour": 9, "minute": 0}}, "timezone": "UTC"},
        "session_mode": "fresh",
        "precheck": null
    }))
    .unwrap();
    let automation = registry
        .create_automation(
            definition,
            100,
            crate::automations::DirectoryIdentity {
                device: 1,
                inode: 1,
            },
        )
        .unwrap();
    let enabled = registry
        .set_automation_enabled(
            automation.id,
            automation.revision,
            Some(crate::automations::Occurrence {
                due_ms: 300,
                local: "fixture".into(),
            }),
            true,
            150,
        )
        .unwrap();
    let claimed = registry
        .claim_automation(
            enabled.id,
            enabled.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            200,
        )
        .unwrap();
    let mut accepted = claimed.accepted.expect("accepted automation run");
    let old_proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("old"),
    };
    let new_proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("new"),
    };
    for (spawning, at) in [(false, 210), (true, 230)] {
        let mut claim = registry
            .claim_agent_dispatch_staged(&accepted, &old_proof, at)
            .unwrap()
            .expect("staged automation claim");
        if spawning {
            let mut launch = source();
            if let HostedSession::Chat(chat) = &mut launch {
                chat.proof = Some(old_proof.clone());
            }
            let (agent, run) = (accepted.agent.id, accepted.run.id);
            assert_eq!(
                registry
                    .reserve_agent_launch_for_claim(agent, run, &mut claim, &launch)
                    .unwrap(),
                ClaimCas::Applied
            );
            assert_eq!(
                registry
                    .mark_agent_launch_spawning(agent, run, &mut claim)
                    .unwrap(),
                ClaimCas::Applied
            );
        }

        registry
            .interrupt_unproven_agent_runs_except(
                at + 10,
                &Retained {
                    current_proof: Some(new_proof.clone()),
                    allow_claim_recovery: true,
                    holder_scan_ok: true,
                    ..Retained::default()
                },
            )
            .unwrap();
        let reconciled = registry
            .reconcile_automation_run(accepted.run.id, at + 15)
            .unwrap()
            .expect("firing reconciled");
        assert_eq!(reconciled.state, crate::automations::FiringState::Accepted);
        assert_eq!(reconciled.waits_for(), None);
        assert!(registry.agent_run_is_queued(accepted.run.id).unwrap());

        let saved = registry.automation(automation.id).unwrap();
        assert!(saved.enabled);
        assert_eq!(saved.blocked, None);
        assert_eq!(saved.active_firing, Some(claimed.firing.id));
        assert!(
            registry
                .unsent_automation_run(&reconciled)
                .unwrap()
                .is_some()
        );
        accepted.run = registry.agent_run(accepted.run.id).unwrap();
    }
}

#[test]
fn stale_dispatcher_cannot_clobber_retracted_run_via_take_back_or_failure() {
    let (mut registry, _directory, request) = fixture();
    let Destination::New(spec) = request.destination else {
        unreachable!()
    };
    let definition = serde_json::from_value(serde_json::json!({
        "name": "Stale dispatcher guard fixture",
        "prompt": "Fixture prompt",
        "agent": spec,
        "schedule": {"pattern": {"daily": {"hour": 9, "minute": 0}}, "timezone": "UTC"},
        "session_mode": "fresh",
        "precheck": null
    }))
    .unwrap();
    let automation = registry
        .create_automation(
            definition,
            100,
            crate::automations::DirectoryIdentity {
                device: 1,
                inode: 1,
            },
        )
        .unwrap();
    let enabled = registry
        .set_automation_enabled(
            automation.id,
            automation.revision,
            Some(crate::automations::Occurrence {
                due_ms: 300,
                local: "fixture".into(),
            }),
            true,
            150,
        )
        .unwrap();
    let claimed = registry
        .claim_automation(
            enabled.id,
            enabled.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            200,
        )
        .unwrap();
    let accepted = claimed.accepted.expect("accepted automation run");
    let old_proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("old"),
    };
    let new_proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("new"),
    };
    let mut stale_claim = registry
        .claim_agent_dispatch_staged(&accepted, &old_proof, 210)
        .unwrap()
        .expect("old daemon claim");
    let stale_expected = Some((stale_claim.revision, Some(stale_claim.claim_id)));

    // Restart retracts and new daemon claims the same run at revision + 1.
    registry
        .interrupt_unproven_agent_runs_except(
            220,
            &Retained {
                current_proof: Some(new_proof.clone()),
                allow_claim_recovery: true,
                holder_scan_ok: true,
                ..Retained::default()
            },
        )
        .unwrap();
    let reclaimed = Accepted {
        agent: registry.agent(accepted.agent.id).unwrap(),
        run: registry.agent_run(accepted.run.id).unwrap(),
        created: true,
    };
    let mut fresh_claim = registry
        .claim_agent_dispatch_staged(&reclaimed, &new_proof, 230)
        .unwrap()
        .expect("new daemon claim");

    // Stale daemon attempts take_back, expected-check, failure update, release,
    // and launch reservation; every single one is refused without mutation.
    assert!(
        !registry
            .take_back_unsent_automation_run(&accepted.run, "stale error", stale_expected)
            .unwrap()
    );
    assert!(
        !registry
            .run_matches_expected(
                accepted.run.id,
                stale_claim.revision,
                Some(stale_claim.claim_id),
            )
            .unwrap()
    );
    assert!(
        registry
            .update_agent_run(
                accepted.run.id,
                stale_claim.revision,
                Update::Finished {
                    state: State::Failed,
                    result: ResultSummary::default(),
                },
                240,
            )
            .is_err()
    );
    assert!(
        !registry
            .release_agent_dispatch_for_claim(accepted.run.id, Some(&stale_claim))
            .unwrap()
    );
    assert_eq!(
        registry
            .reserve_agent_launch_for_claim(
                accepted.agent.id,
                accepted.run.id,
                &mut stale_claim,
                &source(),
            )
            .unwrap(),
        ClaimCas::Superseded
    );

    // The new daemon's claim remains intact and usable.
    assert!(!registry.agent_run_is_queued(accepted.run.id).unwrap());
    assert!(
        registry
            .run_matches_expected(
                accepted.run.id,
                fresh_claim.revision,
                Some(fresh_claim.claim_id),
            )
            .unwrap()
    );
    let mut fresh_launch = source();
    if let HostedSession::Chat(chat) = &mut fresh_launch {
        chat.proof = Some(new_proof);
    }
    assert_eq!(
        registry
            .reserve_agent_launch_for_claim(
                accepted.agent.id,
                accepted.run.id,
                &mut fresh_claim,
                &fresh_launch,
            )
            .unwrap(),
        ClaimCas::Applied
    );
}

#[test]
fn malformed_request_json_does_not_wedge_startup_recovery() {
    let (mut registry, _directory, mut request) = fixture();
    let old_proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("old"),
    };
    let new_proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("new"),
    };

    // Row 1: claimed accepted run with corrupted non-JSON request payload.
    request.idempotency_key = "corrupted-request".into();
    let corrupted = registry.submit_agent(&Origin::User, &request, 10).unwrap();
    assert!(registry.claim_agent_dispatch(&corrupted, 11).unwrap());
    registry
        .db
        .execute(
            "UPDATE agent_runs SET request = 'not-json{' WHERE id = ?1",
            [corrupted.run.id.to_string()],
        )
        .unwrap();

    // Row 2: healthy staged PreLaunch run in the same store.
    request.idempotency_key = "healthy-staged".into();
    let healthy = registry.submit_agent(&Origin::User, &request, 12).unwrap();
    let _claim = registry
        .claim_agent_dispatch_staged(&healthy, &old_proof, 13)
        .unwrap()
        .expect("staged claim");

    // Row 3: staged PreLaunch run held for a newer version (#10962) must stay untouched by C7.
    request.idempotency_key = "held-for-newer".into();
    let held = registry.submit_agent(&Origin::User, &request, 14).unwrap();
    let _held_claim = registry
        .claim_agent_dispatch_staged(&held, &old_proof, 15)
        .unwrap()
        .expect("staged held claim");
    registry.hold_for_newer(&held.run.id.to_string());

    registry
        .interrupt_unproven_agent_runs_except(
            20,
            &Retained {
                current_proof: Some(new_proof),
                allow_claim_recovery: true,
                holder_scan_ok: true,
                ..Retained::default()
            },
        )
        .unwrap();

    assert_eq!(
        registry.agent_run(corrupted.run.id).unwrap().state,
        State::Interrupted
    );
    assert!(registry.agent_run_is_queued(healthy.run.id).unwrap());
    assert_eq!(
        registry.agent_run(held.run.id).unwrap().state,
        State::Interrupted
    );
}

#[test]
fn needs_stop_chat_process_matches_stop_agent_process_conditions() {
    use crate::{
        chat::NativeContinuity,
        model::{CardId, CardKind, HostIncarnation},
        workspace_model::views::Pane,
    };

    let (mut registry, _directory, request) = fixture();
    let HostedSession::Chat(chat) = source() else {
        unreachable!();
    };

    // Unrelated chat with no authority, launch, or agent is already a no-op.
    assert!(!registry.needs_stop_chat_process(&chat).unwrap());

    // An agent_authorities row requires stop_agent_process until cleared.
    registry
        .fresh_agent_authority(&HostedSession::Chat(chat.clone()))
        .unwrap();
    assert!(registry.needs_stop_chat_process(&chat).unwrap());
    assert!(
        !registry
            .stop_agent_process(&HostedSession::Chat(chat.clone()), 1)
            .unwrap()
    );
    assert!(!registry.needs_stop_chat_process(&chat).unwrap());

    // A pending agent_launches reservation requires stop_agent_process.
    let accepted = registry.submit_agent(&Origin::User, &request, 2).unwrap();
    registry
        .reserve_agent_launch(accepted.agent.id, &HostedSession::Chat(chat.clone()))
        .unwrap();
    assert!(registry.needs_stop_chat_process(&chat).unwrap());

    // Bound open agent without $.process_end requires stop_agent_process.
    registry
        .bind_agent(accepted.agent.id, None, HostedSession::Chat(chat.clone()))
        .unwrap();
    assert!(registry.needs_stop_chat_process(&chat).unwrap());

    // A superseded or different process proof for the same ID is a no-op.
    let mut superseded = chat.clone();
    superseded.proof.as_mut().unwrap().host_incarnation = HostIncarnation::new("superseded");
    assert!(!registry.needs_stop_chat_process(&superseded).unwrap());

    // Once stopped with no active runs and no pane missing identity, it is a no-op.
    registry
        .update_agent_run(
            accepted.run.id,
            accepted.run.revision,
            Update::Started {
                provider_key: "turn-1".into(),
            },
            3,
        )
        .unwrap();
    assert!(
        registry
            .stop_agent_process(&HostedSession::Chat(chat.clone()), 4)
            .unwrap()
    );
    assert!(!registry.needs_stop_chat_process(&chat).unwrap());
    assert!(
        !registry
            .stop_agent_process(&HostedSession::Chat(chat.clone()), 5)
            .unwrap()
    );

    // A closed agent is a no-op.
    registry
        .close_agent(&Origin::User, accepted.agent.id)
        .unwrap();
    assert!(!registry.needs_stop_chat_process(&chat).unwrap());

    // If a saved automation pane still lacks provider_session while bound has one,
    // stop still needs to run even after $.process_end is already recorded.
    let auto_origin = Origin::Automation {
        id: uuid::Uuid::new_v4(),
    };
    let auto_request = Submit {
        idempotency_key: "auto-request".into(),
        ..request.clone()
    };
    let auto = registry
        .submit_agent(&auto_origin, &auto_request, 6)
        .unwrap();
    let HostedSession::Chat(mut auto_chat) = source() else {
        unreachable!();
    };
    auto_chat.native_continuity = NativeContinuity::RetainedClaudeActor { protocol: 2 };
    registry
        .bind_agent(auto.agent.id, None, HostedSession::Chat(auto_chat.clone()))
        .unwrap();
    let auto_running = registry
        .update_agent_run(
            auto.run.id,
            auto.run.revision,
            Update::Started {
                provider_key: "auto-turn".into(),
            },
            7,
        )
        .unwrap();
    registry
        .update_agent_run(
            auto.run.id,
            auto_running.revision,
            Update::Finished {
                state: State::Succeeded,
                result: ResultSummary::default(),
            },
            8,
        )
        .unwrap();
    // Seed the unnamed pane before $.process_end is set so keep_confirmed_chat_identities
    // leaves provider_session NULL.
    let mut unnamed = auto_chat.clone();
    unnamed.launch.session_id = None;
    let pane_id = CardId::from_uuid(auto.agent.id.as_uuid());
    registry
        .apply(&ModelEdit::SeedView {
            scope: auto.agent.placement.clone(),
            panes: vec![Pane {
                id: pane_id,
                title: "Automation".into(),
                user_title: None,
                agent_title: None,
                pending_terminal_start: false,
                width_fraction: 0.5,
                scope: None,
                kind: CardKind::Chat(unnamed),
            }],
            closed: vec![],
        })
        .unwrap();
    registry
        .db
        .execute(
            "UPDATE agents SET record = json_set(record, '$.process_end', ?2) WHERE id = ?1",
            params![auto.agent.id.to_string(), auto_chat.id.to_string()],
        )
        .unwrap();
    assert!(registry.needs_stop_chat_process(&auto_chat).unwrap());
    assert!(
        registry
            .stop_agent_process(&HostedSession::Chat(auto_chat.clone()), 9)
            .unwrap()
    );
    assert!(!registry.needs_stop_chat_process(&auto_chat).unwrap());

    // Even when $.process_end is already set, an unsettled active run still requires stopping.
    let second_request = Submit {
        idempotency_key: "second-request".into(),
        ..request
    };
    let second = registry
        .submit_agent(&Origin::User, &second_request, 10)
        .unwrap();
    let HostedSession::Chat(second_chat) = source() else {
        unreachable!();
    };
    registry
        .bind_agent(
            second.agent.id,
            None,
            HostedSession::Chat(second_chat.clone()),
        )
        .unwrap();
    let running = registry
        .update_agent_run(
            second.run.id,
            second.run.revision,
            Update::Started {
                provider_key: "turn-2".into(),
            },
            11,
        )
        .unwrap();
    registry
        .db
        .execute(
            "UPDATE agents SET record = json_set(record, '$.process_end', ?2) WHERE id = ?1",
            params![second.agent.id.to_string(), second_chat.id.to_string()],
        )
        .unwrap();
    assert!(registry.needs_stop_chat_process(&second_chat).unwrap());
    registry
        .update_agent_run(
            second.run.id,
            running.revision,
            Update::Finished {
                state: State::Succeeded,
                result: ResultSummary::default(),
            },
            12,
        )
        .unwrap();
    assert!(!registry.needs_stop_chat_process(&second_chat).unwrap());
}

#[test]
fn adopt_and_register_native_actor_commits_atomically_and_rolls_back_on_ownership_trigger() {
    use crate::{
        account::scope::LaunchAccountScope,
        chat::NativeContinuity,
        daemon::holder_registry::{Kind, Process, Record},
        model::{CardId, CardKind, HostIncarnation, HostSessionId, HostSessionProof},
        workspace_model::views::Pane,
    };
    use std::os::unix::fs::MetadataExt;

    let (mut registry, directory, request) = fixture();
    let accepted = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let HostedSession::Chat(mut old_chat) = source() else {
        unreachable!();
    };
    old_chat.native_continuity = NativeContinuity::RetainedClaudeActor { protocol: 2 };
    let old_proof = old_chat.proof.clone().unwrap();
    let old_hosted = HostedSession::Chat(old_chat.clone());
    registry.fresh_agent_authority(&old_hosted).unwrap();
    registry
        .bind_agent(accepted.agent.id, None, old_hosted.clone())
        .unwrap();
    let pane_id = CardId::from_uuid(accepted.agent.id.as_uuid());
    registry
        .apply(&ModelEdit::SeedView {
            scope: accepted.agent.placement.clone(),
            panes: vec![Pane {
                id: pane_id,
                title: "Chat".into(),
                user_title: None,
                agent_title: None,
                pending_terminal_start: false,
                width_fraction: 0.5,
                scope: None,
                kind: CardKind::Chat(old_chat.clone()),
            }],
            closed: vec![],
        })
        .unwrap();

    let actor = uuid::Uuid::new_v4();
    let owner = Record {
        version: 4,
        build: None,
        kind: Kind::Native,
        application: crate::instance::APPLICATION_ID.into(),
        boot: old_proof.boot_id.clone(),
        terminal: old_chat.id,
        holder: Process { pid: 42, start: 1 },
        root: Process { pid: 43, start: 2 },
    };
    let canonical_home = directory.path().canonicalize().unwrap();
    let metadata = std::fs::metadata(&canonical_home).unwrap();
    let scope = LaunchAccountScope {
        provider: Provider::Claude,
        canonical_home,
        device: metadata.dev(),
        inode: metadata.ino(),
        registered_id: None,
        purge_ids: Vec::new(),
    };
    registry
        .register_pending_native_actor_ownership(actor, &owner, &old_chat, Ok(&scope))
        .unwrap();

    let mut next_chat = old_chat.clone();
    next_chat.proof = Some(HostSessionProof {
        host_session_id: HostSessionId::new("next-host"),
        boot_id: old_proof.boot_id,
        host_incarnation: HostIncarnation::new("next-incarnation"),
    });
    let next_hosted = HostedSession::Chat(next_chat.clone());
    let prepared = super::super::PreparedNativeActorOwnership::prepare_installed(
        actor,
        &owner,
        &next_chat,
        Ok(&scope),
    )
    .unwrap();
    let seq_before: i64 = registry
        .db
        .query_row("SELECT sequence FROM metadata WHERE key = 0", [], |row| {
            row.get(0)
        })
        .unwrap();

    // A failure during native_actor_ownerships promotion must roll back
    // agents, agent_authorities, panes, and metadata.sequence atomically.
    registry
        .db
        .execute_batch(
            "CREATE TRIGGER reject_ownership_promotion BEFORE UPDATE ON native_actor_ownerships
             BEGIN
                 SELECT RAISE(ABORT, 'injected ownership promotion failure');
             END;",
        )
        .unwrap();
    let error = registry
        .adopt_and_register_native_actor(std::slice::from_ref(&old_hosted), false, None, &prepared)
        .unwrap_err();
    assert!(
        error.contains("injected ownership promotion failure"),
        "{error}"
    );
    assert_eq!(
        registry.agent(accepted.agent.id).unwrap().session,
        Some(old_hosted.clone())
    );
    assert_eq!(
        registry
            .retained_agent_authority_source(old_chat.id)
            .unwrap(),
        Some(old_hosted.clone())
    );
    assert_eq!(
        registry
            .pane_view(pane_id)
            .unwrap()
            .unwrap()
            .panes
            .into_iter()
            .find(|pane| pane.id == pane_id)
            .unwrap()
            .kind,
        CardKind::Chat(old_chat.clone())
    );
    let pending = registry.native_actor_ownership(actor).unwrap().unwrap();
    assert!(pending.is_pending());
    assert_eq!(pending.source(), &old_chat);
    let seq_after_rollback: i64 = registry
        .db
        .query_row("SELECT sequence FROM metadata WHERE key = 0", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(seq_after_rollback, seq_before);

    // Dropping the trigger lets all four tables commit together in one transaction.
    registry
        .db
        .execute_batch("DROP TRIGGER reject_ownership_promotion;")
        .unwrap();
    assert!(
        registry
            .adopt_and_register_native_actor(
                std::slice::from_ref(&old_hosted),
                false,
                None,
                &prepared,
            )
            .unwrap()
    );
    assert_eq!(
        registry.agent(accepted.agent.id).unwrap().session,
        Some(next_hosted.clone())
    );
    assert_eq!(
        registry
            .retained_agent_authority_source(old_chat.id)
            .unwrap(),
        Some(next_hosted)
    );
    assert_eq!(
        registry
            .pane_view(pane_id)
            .unwrap()
            .unwrap()
            .panes
            .into_iter()
            .find(|pane| pane.id == pane_id)
            .unwrap()
            .kind,
        CardKind::Chat(next_chat.clone())
    );
    let installed = registry.native_actor_ownership(actor).unwrap().unwrap();
    assert!(!installed.is_pending());
    assert_eq!(installed.source(), &next_chat);
    let seq_after_commit: i64 = registry
        .db
        .query_row("SELECT sequence FROM metadata WHERE key = 0", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(seq_after_commit, seq_before + 1);
}

#[test]
fn drop_waiting_run_atomically_records_local_and_cross_device_removal_replies() {
    use super::super::mailbox::{MailPosted, removal_reply_id};
    use crate::{
        agent_execution::{
            Lineage,
            mailbox::{Inbox, MAX_PENDING, Message, Party, State as Delivery},
        },
        model::MessageId,
    };
    use std::collections::{BTreeMap, BTreeSet};

    let (mut registry, _directory, spawn) = fixture();
    let posted = std::sync::Arc::new(MailPosted::default());
    registry.share_mail_posted(posted.clone());
    let (head, hosted) = agent_in_a_turn(&mut registry, &spawn);
    let agent = head.agent.id;
    let recipient = Lineage(hosted.id());

    let party = |lineage| Party {
        lineage: Some(lineage),
        session: None,
        title: None,
        device: None,
    };
    let queue_message = |registry: &mut Registry, msg: &Message, device: Option<&str>, now: u64| {
        match device {
            Some(device) => {
                registry.keep_carried_message(msg, device).unwrap();
            }
            None => {
                registry.post_message(msg).unwrap();
            }
        }
        match hand_message(registry, &head.agent, &hosted, msg, now) {
            MessageHandoff::Accepted(accepted) => accepted.run.id,
            other => panic!("expected queued message run, got {other:?}"),
        }
    };

    // 1. Local sender whose inbox is ALREADY full at `MAX_PENDING`:
    // `drop_waiting_run` atomically cancels the run, marks the original read,
    // bypasses `MAX_PENDING` to post the deterministic `Party::cagents()` reply,
    // updates `mailbox_attention_heads`, and bumps `mail_posted`.
    let sender = Lineage(TerminalId::new());
    for i in 0..MAX_PENDING as u64 {
        registry
            .post_message(&Message {
                id: MessageId::new(),
                from: Party::user(),
                to: party(sender),
                reply_to: None,
                body: format!("fill {i}"),
                wait_until_ms: None,
                state: Delivery::Pending,
                created_ms: 10 + i,
            })
            .unwrap();
    }
    let local_orig = Message {
        id: MessageId::new(),
        from: party(sender),
        to: party(recipient),
        reply_to: None,
        body: "please check auth".into(),
        wait_until_ms: None,
        state: Delivery::Pending,
        created_ms: 100,
    };
    let local_run = queue_message(&mut registry, &local_orig, None, 101);
    let gen_before = posted.generations().mail;
    let outcome = registry
        .drop_waiting_run(
            agent,
            local_run,
            false,
            "Removed",
            "Worker",
            Some("Worker"),
            Some(hosted.id()),
            102,
        )
        .unwrap()
        .expect("waiting run removed");
    assert_eq!(outcome.cross_device_reply, None);
    assert_eq!(posted.generations().mail, gen_before + 1);
    assert_eq!(
        registry.message(local_orig.id).unwrap().unwrap().state,
        Delivery::Read
    );
    let reply_id = removal_reply_id(local_orig.id);
    let reply = registry
        .message(reply_id)
        .unwrap()
        .expect("deterministic removal reply committed atomically");
    assert!(reply.from.is_cagents());
    assert_eq!(reply.to.lineage, Some(sender));
    assert_eq!(reply.reply_to, Some(local_orig.id));
    assert_eq!(reply.state, Delivery::Pending);
    assert!(reply.body.contains("Worker's chat"), "{}", reply.body);
    let head_id: String = registry
        .db
        .query_row(
            "SELECT message FROM mailbox_attention_heads WHERE lineage = ?1",
            [sender.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(head_id, reply_id.to_string());

    // 2. Non-awaited user message and `Party::cagents()` message emit no reply.
    let unawaited_user = Message {
        id: MessageId::new(),
        from: Party::user(),
        to: party(recipient),
        reply_to: None,
        body: "no wait".into(),
        wait_until_ms: None,
        state: Delivery::Pending,
        created_ms: 110,
    };
    let user_run = queue_message(&mut registry, &unawaited_user, None, 111);
    let gen_before = posted.generations().mail;
    let outcome = registry
        .drop_waiting_run(
            agent,
            user_run,
            false,
            "Removed",
            "Worker",
            Some("Worker"),
            Some(hosted.id()),
            112,
        )
        .unwrap()
        .unwrap();
    assert_eq!(outcome.cross_device_reply, None);
    assert_eq!(posted.generations().mail, gen_before);
    assert!(
        registry
            .message(removal_reply_id(unawaited_user.id))
            .unwrap()
            .is_none()
    );
    let cagents_msg = Message {
        id: MessageId::new(),
        from: Party::cagents(),
        to: party(recipient),
        reply_to: None,
        body: "system note".into(),
        wait_until_ms: Some(500),
        state: Delivery::Pending,
        created_ms: 115,
    };
    let cagents_run = queue_message(&mut registry, &cagents_msg, None, 116);
    let gen_before = posted.generations().mail;
    let outcome = registry
        .drop_waiting_run(
            agent,
            cagents_run,
            false,
            "Removed",
            "Worker",
            Some("Worker"),
            Some(hosted.id()),
            117,
        )
        .unwrap()
        .unwrap();
    assert_eq!(outcome.cross_device_reply, None);
    assert_eq!(posted.generations().mail, gen_before);
    assert!(
        registry
            .message(removal_reply_id(cagents_msg.id))
            .unwrap()
            .is_none()
    );

    // 3. Awaited user message DOES emit a reply to `recipient_lineage = NULL`.
    let awaited_user = Message {
        id: MessageId::new(),
        from: Party::user(),
        to: party(recipient),
        reply_to: None,
        body: "waiting for reply".into(),
        wait_until_ms: Some(500),
        state: Delivery::Pending,
        created_ms: 120,
    };
    let awaited_run = queue_message(&mut registry, &awaited_user, None, 121);
    let gen_before = posted.generations().mail;
    registry
        .drop_waiting_run(
            agent,
            awaited_run,
            false,
            "Removed",
            "Worker",
            Some("Worker"),
            Some(hosted.id()),
            122,
        )
        .unwrap()
        .unwrap();
    assert_eq!(posted.generations().mail, gen_before + 1);
    let user_replies = registry
        .peek_messages(
            None,
            &Inbox {
                all: false,
                replies_to: Some(awaited_user.id),
            },
        )
        .unwrap();
    assert_eq!(user_replies.len(), 1);
    assert_eq!(user_replies[0].id, removal_reply_id(awaited_user.id));

    // 4. Cross-device carried message persists a durable `removed-device-reply:v1:`
    // blob on the `state = 'read'` original row, survives claim recovery, and
    // returns `cross_device_reply = Some("desktop")`.
    let remote_sender = Party {
        lineage: Some(Lineage(TerminalId::new())),
        session: None,
        title: Some("Remote".into()),
        device: Some("desktop".into()),
    };
    let carried = Message {
        id: MessageId::new(),
        from: remote_sender,
        to: party(recipient),
        reply_to: None,
        body: "from desktop".into(),
        wait_until_ms: None,
        state: Delivery::Pending,
        created_ms: 130,
    };
    let carried_run = queue_message(&mut registry, &carried, Some("desktop"), 131);
    let outcome = registry
        .drop_waiting_run(
            agent,
            carried_run,
            false,
            "Removed",
            "Worker",
            Some("Worker"),
            Some(hosted.id()),
            132,
        )
        .unwrap()
        .unwrap();
    assert_eq!(outcome.cross_device_reply.as_deref(), Some("desktop"));
    assert_eq!(
        registry.message(carried.id).unwrap().unwrap().state,
        Delivery::Read
    );
    // Unnamed agent preserves `title: None` while formatting `body` with `agent_label`.
    let carried_unnamed = Message {
        id: MessageId::new(),
        from: carried.from.clone(),
        to: party(recipient),
        reply_to: None,
        body: "from desktop unnamed".into(),
        wait_until_ms: None,
        state: Delivery::Pending,
        created_ms: 135,
    };
    let carried_unnamed_run = queue_message(&mut registry, &carried_unnamed, Some("desktop"), 136);
    let outcome = registry
        .drop_waiting_run(
            agent,
            carried_unnamed_run,
            false,
            "Removed",
            "abcd1234",
            None,
            Some(hosted.id()),
            137,
        )
        .unwrap()
        .unwrap();
    assert_eq!(outcome.cross_device_reply.as_deref(), Some("desktop"));
    // Restart claim recovery must not touch durable `state = 'read'` removal replies.
    registry
        .recover_conversation_claims(uuid::Uuid::new_v4(), &BTreeMap::new(), &BTreeSet::new())
        .unwrap();
    let pending = registry.pending_device_removal_replies("desktop").unwrap();
    assert_eq!(pending.len(), 2);
    assert_eq!(pending[0].reply_id, removal_reply_id(carried.id));
    assert_eq!(pending[0].original_id, carried.id);
    assert_eq!(pending[0].lineage, recipient);
    assert_eq!(pending[0].session, Some(hosted.id()));
    assert_eq!(pending[0].title.as_deref(), Some("Worker"));
    assert!(pending[0].body.contains("Worker's chat"));
    assert_eq!(pending[1].original_id, carried_unnamed.id);
    assert_eq!(pending[1].title, None);
    assert!(pending[1].body.contains("abcd1234's chat"));
    // Exact-blob compare-and-clear ignores a mismatched blob and clears on match.
    registry
        .clear_device_removal_reply(carried.id, b"wrong-blob")
        .unwrap();
    assert_eq!(
        registry
            .pending_device_removal_replies("desktop")
            .unwrap()
            .len(),
        2
    );
    registry
        .clear_device_removal_reply(carried.id, &pending[0].claim_blob)
        .unwrap();
    registry
        .clear_device_removal_reply(carried_unnamed.id, &pending[1].claim_blob)
        .unwrap();
    assert!(
        registry
            .pending_device_removal_replies("desktop")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn same_dispatch_agent_accepts_confirmed_identity_learning_and_rejects_mutations() {
    let agent_with = |session: Option<HostedSession>| {
        let mut agent = Agent::fixture_placed_in(ChannelId::new());
        agent.session = session;
        agent
    };

    // ACP providers (`ReconnectOnly`): first identity learning is allowed.
    for provider in [Provider::Antigravity, Provider::Muse] {
        {
            let HostedSession::Chat(mut unnamed) = source() else {
                unreachable!()
            };
            unnamed.launch.provider = provider;
            unnamed.launch.recipe.program = provider.executable().into();
            unnamed.launch.session_id = None;
            unnamed.native_continuity = crate::chat::NativeContinuity::ReconnectOnly;

            let mut named = unnamed.clone();
            named.launch.session_id = Some("acp-session-1".into());

            let accepted = agent_with(Some(HostedSession::Chat(unnamed)));
            let mut current = accepted.clone();
            current.session = Some(HostedSession::Chat(named.clone()));
            assert!(same_dispatch_agent(&current, &accepted));
            assert!(dispatch_agent_differences(&current, &accepted).is_empty());

            // Moving placement simultaneously with identity learning is still allowed.
            let mut moved = current.clone();
            moved.placement = Placement::Channel(ChannelId::new());
            assert!(same_dispatch_agent(&moved, &accepted));
            assert!(dispatch_agent_differences(&moved, &accepted).is_empty());

            // Already-bound conversation changing to another ID is rejected.
            let mut other = named.clone();
            other.launch.session_id = Some("acp-session-2".into());
            let mut rebound = current.clone();
            rebound.session = Some(HostedSession::Chat(other));
            assert!(!same_dispatch_agent(&rebound, &current));
            assert_eq!(
                dispatch_agent_differences(&rebound, &current),
                vec!["session.launch.session_id"]
            );

            // Clearing an already-bound conversation ID is rejected.
            assert!(!same_dispatch_agent(&accepted, &current));
            assert_eq!(
                dispatch_agent_differences(&accepted, &current),
                vec!["session.launch.session_id"]
            );

            // Promoting an ACP session to Codex Durable continuity is rejected.
            let mut durable_acp = named.clone();
            durable_acp.native_continuity = crate::chat::NativeContinuity::Durable {
                provider_version: "0.157.1".into(),
            };
            let mut bad_continuity = current.clone();
            bad_continuity.session = Some(HostedSession::Chat(durable_acp));
            assert!(!same_dispatch_agent(&bad_continuity, &accepted));
            assert!(
                dispatch_agent_differences(&bad_continuity, &accepted)
                    .contains(&"session.native_continuity")
            );
        }
    }

    // Codex on its own listener: learning first UUID and optional Durable promotion.
    let codex_unnamed = owned_codex();
    let codex_accepted = agent_with(Some(HostedSession::Chat(codex_unnamed.clone())));
    let mut codex_named = with_thread(&codex_unnamed, &Uuid::new_v4().to_string());
    let mut codex_current = codex_accepted.clone();
    codex_current.session = Some(HostedSession::Chat(codex_named.clone()));
    assert!(same_dispatch_agent(&codex_current, &codex_accepted));
    assert!(dispatch_agent_differences(&codex_current, &codex_accepted).is_empty());

    codex_named.native_continuity = crate::chat::NativeContinuity::Durable {
        provider_version: "0.157.1".into(),
    };
    codex_current.session = Some(HostedSession::Chat(codex_named.clone()));
    assert!(same_dispatch_agent(&codex_current, &codex_accepted));
    assert!(dispatch_agent_differences(&codex_current, &codex_accepted).is_empty());

    // Codex without an owned listener cannot learn an identity.
    let mut shared_codex = codex_unnamed.clone();
    shared_codex.owned_codex_listener = None;
    let mut shared_named = shared_codex.clone();
    shared_named.launch.session_id = Some(Uuid::new_v4().to_string());
    let shared_accepted = agent_with(Some(HostedSession::Chat(shared_codex)));
    let mut shared_current = shared_accepted.clone();
    shared_current.session = Some(HostedSession::Chat(shared_named));
    assert!(!same_dispatch_agent(&shared_current, &shared_accepted));

    // Claude / Omp retained actors: first UUID learning is allowed, changing an existing UUID is rejected.
    for provider in [Provider::Claude, Provider::Omp] {
        let HostedSession::Chat(mut unnamed) = source() else {
            unreachable!()
        };
        unnamed.launch.provider = provider;
        unnamed.launch.recipe.program = provider.executable().into();
        unnamed.launch.session_id = None;
        unnamed.native_continuity = crate::chat::NativeContinuity::RetainedClaudeActor {
            protocol: crate::chat::NativeContinuity::RETAINED_ACTOR_PROTOCOL,
        };
        let mut first_named = unnamed.clone();
        first_named.launch.session_id = Some(Uuid::new_v4().to_string());
        let mut second_named = unnamed.clone();
        second_named.launch.session_id = Some(Uuid::new_v4().to_string());

        let accepted = agent_with(Some(HostedSession::Chat(unnamed)));
        let mut current = accepted.clone();
        current.session = Some(HostedSession::Chat(first_named));
        assert!(same_dispatch_agent(&current, &accepted));

        let mut switched = current.clone();
        switched.session = Some(HostedSession::Chat(second_named));
        assert!(!same_dispatch_agent(&switched, &current));
        assert_eq!(
            dispatch_agent_differences(&switched, &current),
            vec!["session.launch.session_id"]
        );
    }

    // Plain (non-retained) Claude cannot learn an identity.
    let HostedSession::Chat(mut plain_claude) = source() else {
        unreachable!()
    };
    plain_claude.launch.session_id = None;
    let mut plain_named = plain_claude.clone();
    plain_named.launch.session_id = Some(Uuid::new_v4().to_string());
    let plain_accepted = agent_with(Some(HostedSession::Chat(plain_claude)));
    let mut plain_current = plain_accepted.clone();
    plain_current.session = Some(HostedSession::Chat(plain_named));
    assert!(!same_dispatch_agent(&plain_current, &plain_accepted));

    // Process, provider, recipe, ownership, spec, and unbound->bound changes must all fail.
    let HostedSession::Chat(mut base_session) = source() else {
        unreachable!()
    };
    base_session.launch.provider = Provider::Antigravity;
    base_session.launch.recipe.program = Provider::Antigravity.executable().into();
    base_session.launch.session_id = None;
    let base = agent_with(Some(HostedSession::Chat(base_session.clone())));

    let mut diff_terminal = base.clone();
    let mut next = base_session.clone();
    next.id = TerminalId::new();
    next.launch.session_id = Some("acp-session-1".into());
    diff_terminal.session = Some(HostedSession::Chat(next));
    assert!(!same_dispatch_agent(&diff_terminal, &base));
    assert!(dispatch_agent_differences(&diff_terminal, &base).contains(&"session.id"));

    let mut diff_proof = base.clone();
    let mut next = base_session.clone();
    next.proof = Some(HostSessionProof {
        host_incarnation: HostIncarnation::new("other"),
        ..base_session.proof.clone().unwrap()
    });
    next.launch.session_id = Some("acp-session-1".into());
    diff_proof.session = Some(HostedSession::Chat(next));
    assert!(!same_dispatch_agent(&diff_proof, &base));
    assert!(dispatch_agent_differences(&diff_proof, &base).contains(&"session.proof"));

    let mut diff_provider = base.clone();
    let mut next = base_session.clone();
    next.launch.provider = Provider::Muse;
    next.launch.session_id = Some("acp-session-1".into());
    diff_provider.session = Some(HostedSession::Chat(next));
    assert!(!same_dispatch_agent(&diff_provider, &base));
    assert!(dispatch_agent_differences(&diff_provider, &base).contains(&"session.launch.provider"));

    let mut diff_cwd = base.clone();
    let mut next = base_session.clone();
    next.launch.recipe.working_directory = "/elsewhere".into();
    next.launch.session_id = Some("acp-session-1".into());
    diff_cwd.session = Some(HostedSession::Chat(next));
    assert!(!same_dispatch_agent(&diff_cwd, &base));
    assert!(dispatch_agent_differences(&diff_cwd, &base).contains(&"session.launch.recipe"));

    let mut diff_origin = base.clone();
    diff_origin.origin = Origin::Automation { id: Uuid::new_v4() };
    assert!(!same_dispatch_agent(&diff_origin, &base));
    assert_eq!(
        dispatch_agent_differences(&diff_origin, &base),
        vec!["origin"]
    );

    let mut diff_spec = base.clone();
    diff_spec.spec.target.directory = "/elsewhere".into();
    assert!(!same_dispatch_agent(&diff_spec, &base));
    assert_eq!(dispatch_agent_differences(&diff_spec, &base), vec!["spec"]);

    let mut unbound = base.clone();
    unbound.session = None;
    assert!(!same_dispatch_agent(&base, &unbound));
    assert_eq!(dispatch_agent_differences(&base, &unbound), vec!["session"]);
}

#[test]
fn validate_and_claim_dispatch_accept_confirmed_identity_learning_and_return_current_agent() {
    let (mut registry, _directory, mut request) = fixture();
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.provider = Provider::Antigravity;
    let first = registry.submit_agent(&Origin::User, &request, 1).unwrap();

    let HostedSession::Chat(mut unnamed) = source() else {
        unreachable!()
    };
    unnamed.launch.provider = Provider::Antigravity;
    unnamed.launch.recipe.program = Provider::Antigravity.executable().into();
    unnamed.launch.session_id = None;
    let proof = unnamed.proof.clone().unwrap();

    registry
        .bind_agent(first.agent.id, None, HostedSession::Chat(unnamed.clone()))
        .unwrap();
    registry
        .report_agent_run(
            first.run.id,
            first.run.revision,
            Update::Finished {
                state: State::Failed,
                result: Default::default(),
            },
            2,
        )
        .unwrap();

    let follow_up = registry
        .submit_agent(
            &Origin::User,
            &Submit {
                name: None,
                destination: Destination::Existing(first.agent.id),
                prompt: "Retry first prompt".into(),
                idempotency_key: "identity-learning-followup".into(),
            },
            3,
        )
        .unwrap();
    assert_eq!(
        follow_up.agent.session,
        Some(HostedSession::Chat(unnamed.clone()))
    );

    let mut named = unnamed.clone();
    named.launch.session_id = Some("acp-confirmed-1".into());
    assert!(
        registry
            .adopt_authenticated_agent_session(
                &[HostedSession::Chat(unnamed)],
                &HostedSession::Chat(named.clone()),
            )
            .unwrap()
    );

    let current = registry.validate_agent_dispatch(&follow_up).unwrap();
    assert_eq!(current.session, Some(HostedSession::Chat(named.clone())));

    let mut wrong_id = follow_up.clone();
    let mut other = named;
    other.launch.session_id = Some("acp-confirmed-2".into());
    wrong_id.agent.session = Some(HostedSession::Chat(other));
    assert!(registry.validate_agent_dispatch(&wrong_id).is_err());
    assert!(
        registry
            .claim_agent_dispatch_staged(&wrong_id, &proof, 4)
            .is_err()
    );

    assert!(
        registry
            .claim_agent_dispatch_staged(&follow_up, &proof, 5)
            .unwrap()
            .is_some()
    );
}

#[test]
fn spawning_clears_abandoned_pending_ownership_and_keeps_unproved_or_installed_blocked() {
    let old_proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("old"),
    };
    let new_proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("new"),
    };

    for (case, pending, proved_abandoned, retired, goes_on) in [
        ("abandoned pending helper", true, true, false, true),
        ("unproved pending helper", true, false, false, false),
        (
            "installed helper marked abandoned",
            false,
            true,
            false,
            false,
        ),
        ("retired pending helper", true, true, true, false),
    ] {
        let (mut registry, _dir, request) = fixture();
        let accepted = registry.submit_agent(&Origin::User, &request, 10).unwrap();
        let mut claim = registry
            .claim_agent_dispatch_staged(&accepted, &old_proof, 11)
            .unwrap()
            .unwrap();
        let mut old_launch = source();
        if let HostedSession::Chat(chat) = &mut old_launch {
            chat.proof = Some(old_proof.clone());
            chat.native_continuity =
                crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
        }
        assert_eq!(
            registry
                .reserve_agent_launch_for_claim(
                    accepted.agent.id,
                    accepted.run.id,
                    &mut claim,
                    &old_launch,
                )
                .unwrap(),
            ClaimCas::Applied
        );
        assert_eq!(
            registry
                .mark_agent_launch_spawning(accepted.agent.id, accepted.run.id, &mut claim)
                .unwrap(),
            ClaimCas::Applied
        );
        let HostedSession::Chat(chat) = &old_launch else {
            unreachable!()
        };
        let owner = crate::daemon::holder_registry::Record {
            version: 4,
            build: None,
            kind: crate::daemon::holder_registry::Kind::Native,
            application: crate::instance::APPLICATION_ID.into(),
            boot: old_proof.boot_id.clone(),
            terminal: chat.id,
            holder: crate::daemon::holder_registry::Process { pid: 50, start: 1 },
            root: crate::daemon::holder_registry::Process { pid: 51, start: 2 },
        };
        let actor = Uuid::new_v4();
        if pending {
            registry
                .register_pending_native_actor_ownership(actor, &owner, chat, Err("fixture"))
                .unwrap();
        } else {
            registry
                .register_native_actor_ownership(actor, &owner, chat, Err("fixture"))
                .unwrap();
        }
        if retired {
            registry
                .commit_native_actor_retirement(actor, &owner, chat, Err("fixture"), None)
                .unwrap();
        }
        let abandoned_pending_actors = if proved_abandoned {
            BTreeSet::from([actor])
        } else {
            BTreeSet::new()
        };
        registry
            .interrupt_unproven_agent_runs_except(
                20,
                &Retained {
                    current_proof: Some(new_proof.clone()),
                    allow_claim_recovery: true,
                    holder_scan_ok: true,
                    abandoned_pending_actors,
                    ..Retained::default()
                },
            )
            .unwrap();

        let run = registry.agent_run(accepted.run.id).unwrap();
        assert_eq!(
            run.state,
            if goes_on {
                State::Accepted
            } else {
                State::Interrupted
            },
            "{case}"
        );
        assert_eq!(
            registry.agent_run_is_queued(accepted.run.id).unwrap(),
            goes_on,
            "{case}"
        );
        assert_eq!(
            registry
                .pending_agent_launch(accepted.agent.id)
                .unwrap()
                .is_none(),
            goes_on,
            "{case}"
        );
        assert_eq!(
            registry.native_actor_ownership(actor).unwrap().is_none(),
            goes_on,
            "{case}"
        );
        assert_eq!(
            registry
                .bind_agent_for_claim(accepted.agent.id, accepted.run.id, &mut claim, old_launch)
                .unwrap(),
            ClaimCas::Superseded,
            "{case}"
        );
    }
}

#[test]
fn a_schedules_run_interrupted_before_prompt_send_leaves_its_schedule_on() {
    let old_proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("old"),
    };
    let new_proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("new"),
    };

    // 1. Cut during PreLaunch (no agent_launches row, e.g. claim recovery
    //    disabled): reconcile_automation_run closes the empty agent, releases
    //    the firing, keeps the schedule enabled, and leaves zero update/cleanup
    //    holds behind.
    for session_mode in ["fresh", "reuse"] {
        let (mut registry, _directory, request) = fixture();
        let Destination::New(spec) = request.destination else {
            unreachable!()
        };
        let definition = serde_json::from_value(serde_json::json!({
            "name": format!("PreLaunch {session_mode}"),
            "prompt": "Fixture prompt",
            "agent": spec,
            "schedule": {"pattern": {"daily": {"hour": 9, "minute": 0}}, "timezone": "UTC"},
            "session_mode": session_mode,
            "precheck": null
        }))
        .unwrap();
        let automation = registry
            .create_automation(
                definition,
                100,
                crate::automations::DirectoryIdentity {
                    device: 1,
                    inode: 1,
                },
            )
            .unwrap();
        let next_occurrence = crate::automations::Occurrence {
            due_ms: 600,
            local: "next".into(),
        };
        let enabled = registry
            .set_automation_enabled(
                automation.id,
                automation.revision,
                Some(crate::automations::Occurrence {
                    due_ms: 300,
                    local: "first".into(),
                }),
                true,
                150,
            )
            .unwrap();
        let claimed = registry
            .claim_automation(
                enabled.id,
                enabled.execution_revision,
                enabled.next.as_ref(),
                crate::automations::Trigger::Scheduled {
                    occurrence: crate::automations::Occurrence {
                        due_ms: 300,
                        local: "first".into(),
                    },
                },
                Some(next_occurrence.clone()),
                true,
                None,
                300,
            )
            .unwrap();
        let accepted = claimed.accepted.expect("accepted automation run");
        let _claim = registry
            .claim_agent_dispatch_staged(&accepted, &old_proof, 310)
            .unwrap()
            .expect("staged automation claim");
        registry
            .interrupt_unproven_agent_runs_except(
                320,
                &Retained {
                    current_proof: Some(new_proof.clone()),
                    allow_claim_recovery: false,
                    holder_scan_ok: true,
                    ..Retained::default()
                },
            )
            .unwrap();
        assert_eq!(
            registry.agent_run(accepted.run.id).unwrap().state,
            State::Interrupted,
            "{session_mode}"
        );
        assert!(super::surely_unsent(&registry.db, accepted.run.id).unwrap());
        assert!(
            registry
                .run_interrupted_before_send(accepted.run.id)
                .unwrap(),
            "{session_mode}"
        );

        let reconciled = registry
            .reconcile_automation_run(accepted.run.id, 325)
            .unwrap()
            .expect("firing reconciled");
        assert_eq!(
            reconciled.state,
            crate::automations::FiringState::Interrupted,
            "{session_mode}"
        );
        assert!(!reconciled.release_pending, "{session_mode}");

        let saved = registry.automation(automation.id).unwrap();
        assert!(saved.enabled, "{session_mode}");
        assert_eq!(saved.blocked, None, "{session_mode}");
        assert_eq!(saved.active_firing, None, "{session_mode}");
        assert_eq!(saved.next, Some(next_occurrence.clone()), "{session_mode}");
        assert_eq!(saved.reuse_agent, None, "{session_mode}");
        assert!(
            registry.agent(accepted.agent.id).unwrap().closed,
            "{session_mode}"
        );
        assert!(
            registry.agent_update_holds(None).unwrap().is_empty(),
            "{session_mode}"
        );
        assert!(
            registry.active_agents().unwrap().is_empty(),
            "{session_mode}"
        );
        assert!(
            registry.cleanup_execution_is_quiescent().unwrap(),
            "{session_mode}"
        );

        let second = registry
            .claim_automation(
                saved.id,
                saved.execution_revision,
                saved.next.as_ref(),
                crate::automations::Trigger::Scheduled {
                    occurrence: next_occurrence,
                },
                Some(crate::automations::Occurrence {
                    due_ms: 900,
                    local: "third".into(),
                }),
                true,
                None,
                600,
            )
            .unwrap();
        let next_accepted = second.accepted.expect("later occurrence accepted");
        assert_ne!(next_accepted.agent.id, accepted.agent.id, "{session_mode}");
    }

    // 2. Cut during Spawning with an agent_launches row (Codex or unproved
    //    Claude): reconcile_automation_run leaves the schedule enabled while
    //    keeping release_pending so close_owned can prove launch teardown,
    //    clear agent_launches, close the agent, and finish_automation_release
    //    without leaking live_agents or agent_launches.
    for (case, provider, session_mode, block_claude) in [
        ("codex fresh", Provider::Codex, "fresh", false),
        ("codex reuse", Provider::Codex, "reuse", false),
        ("claude occupied fresh", Provider::Claude, "fresh", true),
        ("claude occupied reuse", Provider::Claude, "reuse", true),
    ] {
        let (mut registry, _directory, mut request) = fixture();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.provider = provider;
        let definition = serde_json::from_value(serde_json::json!({
            "name": format!("Schedule {case}"),
            "prompt": "Fixture prompt",
            "agent": spec,
            "schedule": {"pattern": {"daily": {"hour": 9, "minute": 0}}, "timezone": "UTC"},
            "session_mode": session_mode,
            "precheck": null
        }))
        .unwrap();
        let automation = registry
            .create_automation(
                definition,
                100,
                crate::automations::DirectoryIdentity {
                    device: 1,
                    inode: 1,
                },
            )
            .unwrap();
        let next_occurrence = crate::automations::Occurrence {
            due_ms: 600,
            local: "next".into(),
        };
        let enabled = registry
            .set_automation_enabled(
                automation.id,
                automation.revision,
                Some(crate::automations::Occurrence {
                    due_ms: 300,
                    local: "first".into(),
                }),
                true,
                150,
            )
            .unwrap();
        let claimed = registry
            .claim_automation(
                enabled.id,
                enabled.execution_revision,
                enabled.next.as_ref(),
                crate::automations::Trigger::Scheduled {
                    occurrence: crate::automations::Occurrence {
                        due_ms: 300,
                        local: "first".into(),
                    },
                },
                Some(next_occurrence.clone()),
                true,
                None,
                300,
            )
            .unwrap();
        let accepted = claimed.accepted.expect("accepted automation run");
        let mut claim = registry
            .claim_agent_dispatch_staged(&accepted, &old_proof, 310)
            .unwrap()
            .expect("staged automation claim");
        let mut launch = source();
        if let HostedSession::Chat(chat) = &mut launch {
            chat.launch.provider = provider;
            chat.proof = Some(old_proof.clone());
        }
        assert_eq!(
            registry
                .reserve_agent_launch_for_claim(
                    accepted.agent.id,
                    accepted.run.id,
                    &mut claim,
                    &launch,
                )
                .unwrap(),
            ClaimCas::Applied
        );
        assert_eq!(
            registry
                .mark_agent_launch_spawning(accepted.agent.id, accepted.run.id, &mut claim)
                .unwrap(),
            ClaimCas::Applied
        );
        let occupied_sessions = if block_claude {
            BTreeSet::from([launch.id()])
        } else {
            BTreeSet::new()
        };
        registry
            .interrupt_unproven_agent_runs_except(
                320,
                &Retained {
                    current_proof: Some(new_proof.clone()),
                    allow_claim_recovery: true,
                    occupied_sessions,
                    holder_scan_ok: true,
                    ..Retained::default()
                },
            )
            .unwrap();

        assert_eq!(
            registry.agent_run(accepted.run.id).unwrap().state,
            State::Interrupted,
            "{case}"
        );
        assert!(
            registry
                .run_interrupted_before_send(accepted.run.id)
                .unwrap(),
            "{case}"
        );

        let reconciled = registry
            .reconcile_automation_run(accepted.run.id, 325)
            .unwrap()
            .expect("firing reconciled");
        assert_eq!(
            reconciled.state,
            crate::automations::FiringState::Interrupted,
            "{case}"
        );
        // Launch row still exists, so release stays pending for close_owned
        // while the schedule itself stays enabled and unblocked.
        assert!(reconciled.release_pending, "{case}");

        let during_release = registry.automation(automation.id).unwrap();
        assert!(during_release.enabled, "{case}");
        assert_eq!(during_release.blocked, None, "{case}");
        assert_eq!(
            during_release.active_firing,
            Some(claimed.firing.id),
            "{case}"
        );
        assert_eq!(during_release.next, Some(next_occurrence.clone()), "{case}");
        assert!(
            !registry
                .automation_audit(automation.id, None, 100)
                .unwrap()
                .events
                .iter()
                .any(|event| event.cause == crate::automations::LifecycleCause::RunInterrupted),
            "{case}"
        );
        let pending_attention = registry.pending_automation_attention(100).unwrap();
        assert!(
            pending_attention.iter().all(|item| {
                item.event
                    .content
                    .as_ref()
                    .is_none_or(|content| !content.preview.starts_with("Its automation is paused."))
            }),
            "{case}"
        );

        // Once close_owned proves teardown of the lost launch, clearing
        // agent_launches + closing the agent + finish_automation_release
        // releases the firing with zero leaked rows.
        registry
            .retire_agent_process_authority(&launch, true)
            .unwrap();
        registry
            .clear_quiescent_agent_launch(accepted.agent.id, &launch)
            .unwrap();
        let closed = registry
            .close_agent(&accepted.agent.origin, accepted.agent.id)
            .unwrap();
        assert!(closed.closed, "{case}");
        registry
            .finish_automation_release(claimed.firing.id, &closed, 330)
            .unwrap();

        let saved = registry.automation(automation.id).unwrap();
        assert!(saved.enabled, "{case}");
        assert_eq!(saved.blocked, None, "{case}");
        assert_eq!(saved.active_firing, None, "{case}");
        assert_eq!(saved.next, Some(next_occurrence.clone()), "{case}");
        assert_eq!(saved.reuse_agent, None, "{case}");
        assert!(
            registry
                .pending_agent_launch(accepted.agent.id)
                .unwrap()
                .is_none(),
            "{case}"
        );
        assert!(
            registry.agent_update_holds(None).unwrap().is_empty(),
            "{case}"
        );
        assert!(registry.active_agents().unwrap().is_empty(), "{case}");
        assert!(registry.cleanup_execution_is_quiescent().unwrap(), "{case}");

        // The schedule's next occurrence can fire cleanly without manual intervention.
        let second = registry
            .claim_automation(
                saved.id,
                saved.execution_revision,
                saved.next.as_ref(),
                crate::automations::Trigger::Scheduled {
                    occurrence: next_occurrence,
                },
                Some(crate::automations::Occurrence {
                    due_ms: 900,
                    local: "third".into(),
                }),
                true,
                None,
                600,
            )
            .unwrap();
        let next_accepted = second.accepted.expect("later occurrence accepted");
        assert_ne!(next_accepted.agent.id, accepted.agent.id, "{case}");
    }

    // Contrast: once commit_agent_send removes the pre-launch claim, an
    // interrupted run may have sent its prompt and must still pause its schedule.
    let (mut registry, _directory, request) = fixture();
    let Destination::New(spec) = request.destination else {
        unreachable!()
    };
    let definition = serde_json::from_value(serde_json::json!({
        "name": "Schedule after send",
        "prompt": "Fixture prompt",
        "agent": spec,
        "schedule": {"pattern": {"daily": {"hour": 9, "minute": 0}}, "timezone": "UTC"},
        "session_mode": "fresh",
        "precheck": null
    }))
    .unwrap();
    let automation = registry
        .create_automation(
            definition,
            100,
            crate::automations::DirectoryIdentity {
                device: 1,
                inode: 1,
            },
        )
        .unwrap();
    let enabled = registry
        .set_automation_enabled(
            automation.id,
            automation.revision,
            Some(crate::automations::Occurrence {
                due_ms: 300,
                local: "first".into(),
            }),
            true,
            150,
        )
        .unwrap();
    let claimed = registry
        .claim_automation(
            enabled.id,
            enabled.execution_revision,
            enabled.next.as_ref(),
            crate::automations::Trigger::Scheduled {
                occurrence: crate::automations::Occurrence {
                    due_ms: 300,
                    local: "first".into(),
                },
            },
            Some(crate::automations::Occurrence {
                due_ms: 600,
                local: "next".into(),
            }),
            true,
            None,
            300,
        )
        .unwrap();
    let accepted = claimed.accepted.expect("accepted automation run");
    let mut claim = registry
        .claim_agent_dispatch_staged(&accepted, &old_proof, 310)
        .unwrap()
        .expect("staged claim");
    let mut launch = source();
    if let HostedSession::Chat(chat) = &mut launch {
        chat.proof = Some(old_proof);
    }
    assert_eq!(
        registry
            .reserve_agent_launch_for_claim(accepted.agent.id, accepted.run.id, &mut claim, &launch)
            .unwrap(),
        ClaimCas::Applied
    );
    assert_eq!(
        registry
            .mark_agent_launch_spawning(accepted.agent.id, accepted.run.id, &mut claim)
            .unwrap(),
        ClaimCas::Applied
    );
    assert_eq!(
        registry
            .bind_agent_for_claim(accepted.agent.id, accepted.run.id, &mut claim, launch)
            .unwrap(),
        ClaimCas::Applied
    );
    assert_eq!(
        registry.commit_agent_send(accepted.run.id, &claim).unwrap(),
        ClaimCas::Applied
    );
    registry
        .interrupt_unproven_agent_runs_except(
            320,
            &Retained {
                current_proof: Some(new_proof),
                allow_claim_recovery: true,
                holder_scan_ok: true,
                ..Retained::default()
            },
        )
        .unwrap();

    assert_eq!(
        registry.agent_run(accepted.run.id).unwrap().state,
        State::Interrupted
    );
    assert!(
        !registry
            .run_interrupted_before_send(accepted.run.id)
            .unwrap()
    );
    let reconciled = registry
        .reconcile_automation_run(accepted.run.id, 325)
        .unwrap()
        .expect("firing reconciled");
    assert_eq!(
        reconciled.state,
        crate::automations::FiringState::Interrupted
    );
    assert!(reconciled.release_pending);
    let saved = registry.automation(automation.id).unwrap();
    assert!(!saved.enabled);
    assert!(saved.blocked.is_some());
    assert_eq!(saved.active_firing, Some(claimed.firing.id));
    assert_eq!(saved.next, None);
    assert!(
        registry
            .automation_audit(automation.id, None, 100)
            .unwrap()
            .events
            .iter()
            .any(|event| event.cause == crate::automations::LifecycleCause::RunInterrupted)
    );
}

#[test]
fn sending_retained_recovery_and_downgrade_safety() {
    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "snake_case")]
    #[allow(dead_code)]
    enum LegacyClaimStage {
        PreLaunch,
        Spawning,
        PreSend,
    }
    #[derive(Debug, Deserialize)]
    #[allow(dead_code)]
    struct LegacyPreLaunchClaim {
        claim_id: Uuid,
        stage: LegacyClaimStage,
    }

    let (mut registry, _directory, request) = fixture();
    let old_proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot-1"),
        host_incarnation: HostIncarnation::new("old"),
    };
    let new_proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot-1"),
        host_incarnation: HostIncarnation::new("new"),
    };
    let reboot_proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot-2"),
        host_incarnation: HostIncarnation::new("reboot"),
    };

    let initial = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let mut session = source();
    if let HostedSession::Chat(chat) = &mut session {
        chat.proof = Some(old_proof.clone());
        chat.native_continuity = crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
    }
    registry
        .bind_agent(initial.agent.id, None, session.clone())
        .unwrap();
    let started = registry
        .update_agent_run(
            initial.run.id,
            initial.run.revision,
            Update::Started {
                provider_key: "first-turn".into(),
            },
            2,
        )
        .unwrap();
    registry
        .update_agent_run(
            started.id,
            started.revision,
            Update::Finished {
                state: State::Succeeded,
                result: ResultSummary::default(),
            },
            3,
        )
        .unwrap();

    let mut adopted_same_boot = session.clone();
    if let HostedSession::Chat(chat) = &mut adopted_same_boot {
        chat.proof = Some(new_proof.clone());
    }
    let actor_a = Uuid::new_v4();
    let actor_b = Uuid::new_v4();

    let raw_claim_json = |reg: &Registry, run: RunId| -> Option<String> {
        reg.db
            .query_row(
                "SELECT json_extract(request, '$.pre_launch_claim') FROM agent_runs WHERE id = ?1",
                [run.to_string()],
                |row| row.get(0),
            )
            .unwrap()
    };

    // 1. PreSend omits actor_instance and once_name (downgrade byte-for-byte
    //    compatible), whereas arm_retained_send writes stage="sending_retained"
    //    which fails closed under legacy PreLaunchClaim decoding.
    let run1 = registry
        .submit_agent(&Origin::User, &follow_up(initial.agent.id, "r1"), 10)
        .unwrap();
    let mut claim1 = registry
        .claim_agent_dispatch_staged(&run1, &old_proof, 11)
        .unwrap()
        .expect("pre-send claim");
    assert_eq!(claim1.stage, ClaimStage::PreSend);
    assert_eq!(claim1.actor_instance, None);
    assert_eq!(claim1.once_name, None);
    let pre_send_json = raw_claim_json(&registry, run1.run.id).unwrap();
    assert!(!pre_send_json.contains("actor_instance"), "{pre_send_json}");
    assert!(!pre_send_json.contains("once_name"), "{pre_send_json}");
    assert!(serde_json::from_str::<LegacyPreLaunchClaim>(&pre_send_json).is_ok());

    let once1 = crate::host::chat::retained_actor::run_claim_name(run1.run.id, claim1.claim_id);
    assert_eq!(
        registry
            .arm_retained_send(run1.run.id, &mut claim1, actor_a, once1.clone())
            .unwrap(),
        ClaimCas::Applied
    );
    assert_eq!(claim1.stage, ClaimStage::SendingRetained);
    assert_eq!(claim1.actor_instance, Some(actor_a));
    assert_eq!(claim1.once_name.as_deref(), Some(once1.as_str()));
    let sending_json = raw_claim_json(&registry, run1.run.id).unwrap();
    assert!(
        sending_json.contains("\"sending_retained\""),
        "{sending_json}"
    );
    assert!(
        serde_json::from_str::<LegacyPreLaunchClaim>(&sending_json).is_err(),
        "legacy decoder must reject sending_retained so older daemons fail closed"
    );

    let pending = registry.pending_retained_sends(&new_proof).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].run, run1.run.id);
    assert_eq!(pending[0].actor_instance, actor_a);
    assert_eq!(pending[0].once_name, once1);
    assert!(
        registry
            .pending_retained_sends(&old_proof)
            .unwrap()
            .is_empty()
    );
    assert!(
        registry
            .pending_retained_sends(&reboot_proof)
            .unwrap()
            .is_empty()
    );

    // 2. Untaken on matching surviving actor retracts to UNSENT (revision += 1,
    //    agent_dispatches deleted, $.pre_launch_claim cleared) and preserves
    //    $.retained_send_attempt with the exact same (actor_instance, once_name).
    registry
        .interrupt_unproven_agent_runs_except(
            12,
            &Retained {
                current_proof: Some(new_proof.clone()),
                allow_claim_recovery: true,
                adopted_chats: vec![AdoptedChat {
                    session: adopted_same_boot.clone(),
                    actor: Some(actor_a),
                }],
                holder_scan_ok: true,
                sending_verdicts: BTreeMap::from([(
                    (run1.run.id, claim1.claim_id),
                    RetainedSendVerdict::Untaken,
                )]),
                ..Retained::default()
            },
        )
        .unwrap();
    let retracted1 = registry.agent_run(run1.run.id).unwrap();
    assert_eq!(retracted1.state, State::Accepted);
    assert_eq!(retracted1.revision, run1.run.revision + 1);
    assert!(registry.agent_run_is_queued(run1.run.id).unwrap());
    assert_eq!(raw_claim_json(&registry, run1.run.id), None);
    assert_eq!(
        registry.retained_send_attempt(run1.run.id).unwrap(),
        Some(RetainedSendAttempt {
            actor_instance: actor_a,
            once_name: once1.clone(),
        })
    );

    // 3. Deliberate ask_agent_run_again clears $.retained_send_attempt so the
    //    next send mints a fresh once_name, and take_back_in(..., true)
    //    (continuation) also clears $.retained_send_attempt.
    registry.ask_agent_run_again(run1.run.id).unwrap();
    assert_eq!(registry.retained_send_attempt(run1.run.id).unwrap(), None);

    // Re-arm and test Taken (even while run1 is in retained.runs): strips
    // $.pre_launch_claim and $.retained_send_attempt, keeps agent_dispatches,
    // does NOT retract or interrupt.
    let run1_reloaded = Accepted {
        agent: registry.agent(initial.agent.id).unwrap(),
        run: registry.agent_run(run1.run.id).unwrap(),
        created: true,
    };
    let mut claim1b = registry
        .claim_agent_dispatch_staged(&run1_reloaded, &old_proof, 13)
        .unwrap()
        .unwrap();
    let once1b = crate::host::chat::retained_actor::run_claim_name(run1.run.id, claim1b.claim_id);
    assert_ne!(once1b, once1);
    assert_eq!(
        registry
            .arm_retained_send(run1.run.id, &mut claim1b, actor_a, once1b.clone())
            .unwrap(),
        ClaimCas::Applied
    );
    registry
        .interrupt_unproven_agent_runs_except(
            14,
            &Retained {
                runs: vec![(run1.run.id, session.clone())],
                actors: vec![session.clone()],
                current_proof: Some(new_proof.clone()),
                allow_claim_recovery: true,
                adopted_chats: vec![AdoptedChat {
                    session: adopted_same_boot.clone(),
                    actor: Some(actor_a),
                }],
                holder_scan_ok: true,
                sending_verdicts: BTreeMap::from([(
                    (run1.run.id, claim1b.claim_id),
                    RetainedSendVerdict::Taken,
                )]),
                ..Retained::default()
            },
        )
        .unwrap();
    assert_eq!(
        registry.agent_run(run1.run.id).unwrap().state,
        State::Accepted
    );
    assert!(!registry.agent_run_is_queued(run1.run.id).unwrap());
    assert_eq!(raw_claim_json(&registry, run1.run.id), None);
    assert_eq!(registry.retained_send_attempt(run1.run.id).unwrap(), None);

    // Continuation via take_back_in(..., true) clears $.retained_send_attempt.
    let started1 = registry
        .update_agent_run(
            run1.run.id,
            run1_reloaded.run.revision,
            Update::Started {
                provider_key: "turn-2".into(),
            },
            15,
        )
        .unwrap();
    {
        let tx = registry.db.transaction().unwrap();
        let attempt = RetainedSendAttempt {
            actor_instance: actor_a,
            once_name: once1b,
        };
        tx.execute(
            "UPDATE agent_runs SET request = json_set(request, '$.retained_send_attempt', json(?2)) WHERE id = ?1",
            params![started1.id.to_string(), encode(&attempt).unwrap()],
        )
        .unwrap();
        take_back_in(&tx, started1.clone(), true).unwrap();
        tx.commit().unwrap();
    }
    assert_eq!(registry.retained_send_attempt(run1.run.id).unwrap(), None);
    let cont_run = registry.agent_run(run1.run.id).unwrap();
    registry
        .update_agent_run(
            cont_run.id,
            cont_run.revision,
            Update::Finished {
                state: State::Cancelled,
                result: ResultSummary::default(),
            },
            16,
        )
        .unwrap();

    // 4. Pending keeps SendingRetained intact and protected from interrupt_unproven,
    //    then settles via settle_sending_retained (and still_retained = true
    //    refuses Untaken retraction).
    let run2 = registry
        .submit_agent(&Origin::User, &follow_up(initial.agent.id, "r2"), 20)
        .unwrap();
    let mut claim2 = registry
        .claim_agent_dispatch_staged(&run2, &old_proof, 21)
        .unwrap()
        .unwrap();
    let once2 = crate::host::chat::retained_actor::run_claim_name(run2.run.id, claim2.claim_id);
    assert_eq!(
        registry
            .arm_retained_send(run2.run.id, &mut claim2, actor_a, once2.clone())
            .unwrap(),
        ClaimCas::Applied
    );
    registry
        .interrupt_unproven_agent_runs_except(
            22,
            &Retained {
                runs: vec![(run2.run.id, session.clone())],
                actors: vec![session.clone()],
                current_proof: Some(new_proof.clone()),
                allow_claim_recovery: true,
                adopted_chats: vec![AdoptedChat {
                    session: adopted_same_boot.clone(),
                    actor: Some(actor_a),
                }],
                holder_scan_ok: true,
                sending_verdicts: BTreeMap::from([(
                    (run2.run.id, claim2.claim_id),
                    RetainedSendVerdict::Pending,
                )]),
                ..Retained::default()
            },
        )
        .unwrap();
    assert_eq!(
        registry.agent_run(run2.run.id).unwrap().state,
        State::Accepted
    );
    assert!(raw_claim_json(&registry, run2.run.id).is_some());
    assert!(
        !registry
            .settle_sending_retained(
                run2.run.id,
                &claim2,
                RetainedSendVerdict::Untaken,
                &new_proof,
                true,
            )
            .unwrap(),
        "still_retained = true must refuse Untaken retraction"
    );
    assert!(
        registry
            .settle_sending_retained(
                run2.run.id,
                &claim2,
                RetainedSendVerdict::Untaken,
                &new_proof,
                false,
            )
            .unwrap()
    );
    assert!(registry.agent_run_is_queued(run2.run.id).unwrap());
    assert_eq!(
        registry.retained_send_attempt(run2.run.id).unwrap(),
        Some(RetainedSendAttempt {
            actor_instance: actor_a,
            once_name: once2,
        })
    );
    // Cancelling a retracted run strips $.retained_send_attempt and keeps it
    // out of queued_agent_runs.
    let run2_retracted = registry.agent_run(run2.run.id).unwrap();
    registry
        .update_agent_run(
            run2_retracted.id,
            run2_retracted.revision,
            Update::Finished {
                state: State::Cancelled,
                result: ResultSummary::default(),
            },
            23,
        )
        .unwrap();
    assert_eq!(registry.retained_send_attempt(run2.run.id).unwrap(), None);
    assert!(
        registry
            .pending_retained_sends(&new_proof)
            .unwrap()
            .is_empty()
    );

    // 5. Fail-closed cases: dead helper, mismatched actor_instance, absent
    //    verdict (RPC error), and cross-boot all settle to State::Interrupted.
    let mut ack: Option<RunId> = None;
    for (idx, case) in ["dead", "mismatched_actor", "absent_verdict", "cross_boot"]
        .into_iter()
        .enumerate()
    {
        let accepted = registry
            .submit_agent_with_spec(
                &Origin::User,
                &follow_up(initial.agent.id, &format!("fail-closed-{case}")),
                Selection::default(),
                ack,
                30 + idx as u64 * 10,
            )
            .unwrap();
        let mut claim = registry
            .claim_agent_dispatch_staged(&accepted, &old_proof, 31 + idx as u64 * 10)
            .unwrap()
            .unwrap();
        let once =
            crate::host::chat::retained_actor::run_claim_name(accepted.run.id, claim.claim_id);
        assert_eq!(
            registry
                .arm_retained_send(accepted.run.id, &mut claim, actor_a, once)
                .unwrap(),
            ClaimCas::Applied
        );
        let retained = match case {
            "dead" => Retained {
                current_proof: Some(new_proof.clone()),
                allow_claim_recovery: true,
                adopted_chats: Vec::new(),
                holder_scan_ok: true,
                sending_verdicts: BTreeMap::from([(
                    (accepted.run.id, claim.claim_id),
                    RetainedSendVerdict::Untaken,
                )]),
                ..Retained::default()
            },
            "mismatched_actor" => Retained {
                current_proof: Some(new_proof.clone()),
                allow_claim_recovery: true,
                adopted_chats: vec![AdoptedChat {
                    session: adopted_same_boot.clone(),
                    actor: Some(actor_b),
                }],
                holder_scan_ok: true,
                sending_verdicts: BTreeMap::from([(
                    (accepted.run.id, claim.claim_id),
                    RetainedSendVerdict::Untaken,
                )]),
                ..Retained::default()
            },
            "absent_verdict" => Retained {
                current_proof: Some(new_proof.clone()),
                allow_claim_recovery: true,
                adopted_chats: vec![AdoptedChat {
                    session: adopted_same_boot.clone(),
                    actor: Some(actor_a),
                }],
                holder_scan_ok: true,
                sending_verdicts: BTreeMap::new(),
                ..Retained::default()
            },
            "cross_boot" => Retained {
                current_proof: Some(reboot_proof.clone()),
                allow_claim_recovery: true,
                adopted_chats: vec![AdoptedChat {
                    session: adopted_same_boot.clone(),
                    actor: Some(actor_a),
                }],
                holder_scan_ok: true,
                sending_verdicts: BTreeMap::from([(
                    (accepted.run.id, claim.claim_id),
                    RetainedSendVerdict::Untaken,
                )]),
                ..Retained::default()
            },
            _ => unreachable!(),
        };
        registry
            .interrupt_unproven_agent_runs_except(32 + idx as u64 * 10, &retained)
            .unwrap();
        assert_eq!(
            registry.agent_run(accepted.run.id).unwrap().state,
            State::Interrupted,
            "fail-closed case {case} must interrupt"
        );
        assert!(!registry.agent_run_is_queued(accepted.run.id).unwrap());
        assert_eq!(raw_claim_json(&registry, accepted.run.id), None);
        ack = Some(accepted.run.id);
    }

    // 6. Deferred Pending run whose helper is later lost fails closed via
    //    interrupt_lost_sending_retained.
    let lost = registry
        .submit_agent_with_spec(
            &Origin::User,
            &follow_up(initial.agent.id, "lost-deferred"),
            Selection::default(),
            ack,
            90,
        )
        .unwrap();
    let mut lost_claim = registry
        .claim_agent_dispatch_staged(&lost, &old_proof, 91)
        .unwrap()
        .unwrap();
    let lost_once =
        crate::host::chat::retained_actor::run_claim_name(lost.run.id, lost_claim.claim_id);
    assert_eq!(
        registry
            .arm_retained_send(lost.run.id, &mut lost_claim, actor_a, lost_once)
            .unwrap(),
        ClaimCas::Applied
    );
    assert!(
        registry
            .interrupt_lost_sending_retained(lost.run.id, &lost_claim, 92)
            .unwrap()
    );
    assert_eq!(
        registry.agent_run(lost.run.id).unwrap().state,
        State::Interrupted
    );
    assert_eq!(raw_claim_json(&registry, lost.run.id), None);
    assert!(
        !super::surely_unsent(&registry.db, lost.run.id).unwrap(),
        "the helper may have had the prompt"
    );
}

#[test]
fn second_crash_at_pre_send_preserves_retained_send_attempt_and_fails_closed_otherwise() {
    let (mut registry, _directory, request) = fixture();
    let proof1 = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot-1"),
        host_incarnation: HostIncarnation::new("d1"),
    };
    let proof2 = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot-1"),
        host_incarnation: HostIncarnation::new("d2"),
    };
    let proof3 = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot-1"),
        host_incarnation: HostIncarnation::new("d3"),
    };
    let reboot_proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot-2"),
        host_incarnation: HostIncarnation::new("d4"),
    };

    let initial = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let mut session = source();
    if let HostedSession::Chat(chat) = &mut session {
        chat.proof = Some(proof1.clone());
        chat.launch.session_id = Some(Uuid::new_v4().to_string());
        chat.native_continuity = crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
    }
    registry
        .bind_agent(initial.agent.id, None, session.clone())
        .unwrap();
    let started = registry
        .update_agent_run(
            initial.run.id,
            initial.run.revision,
            Update::Started {
                provider_key: "turn-0".into(),
            },
            2,
        )
        .unwrap();
    registry
        .update_agent_run(
            started.id,
            started.revision,
            Update::Finished {
                state: State::Succeeded,
                result: ResultSummary::default(),
            },
            3,
        )
        .unwrap();

    let actor_a = Uuid::new_v4();
    let actor_b = Uuid::new_v4();
    let adopted_with = |proof: &HostSessionProof| {
        let mut s = session.clone();
        if let HostedSession::Chat(chat) = &mut s {
            chat.proof = Some(proof.clone());
        }
        s
    };

    // 1. Daemon 1 arms SendingRetained, crashes; Daemon 2 retracts Untaken
    //    preserving $.retained_send_attempt, re-claims at PreSend, and crashes
    //    a SECOND time before arm_retained_send.
    let run1 = registry
        .submit_agent(&Origin::User, &follow_up(initial.agent.id, "crash-2"), 10)
        .unwrap();
    let mut claim1 = registry
        .claim_agent_dispatch_staged(&run1, &proof1, 11)
        .unwrap()
        .unwrap();
    let once1 = crate::host::chat::retained_actor::run_claim_name(run1.run.id, claim1.claim_id);
    assert_eq!(
        registry
            .arm_retained_send(run1.run.id, &mut claim1, actor_a, once1.clone())
            .unwrap(),
        ClaimCas::Applied
    );
    let session2 = adopted_with(&proof2);
    assert!(
        registry
            .adopt_authenticated_agent_session(&[session.clone()], &session2)
            .unwrap()
    );
    registry
        .interrupt_unproven_agent_runs_except(
            12,
            &Retained {
                current_proof: Some(proof2.clone()),
                allow_claim_recovery: true,
                adopted_chats: vec![AdoptedChat {
                    session: session2.clone(),
                    actor: Some(actor_a),
                }],
                holder_scan_ok: true,
                sending_verdicts: BTreeMap::from([(
                    (run1.run.id, claim1.claim_id),
                    RetainedSendVerdict::Untaken,
                )]),
                ..Retained::default()
            },
        )
        .unwrap();
    assert_eq!(
        registry.retained_send_attempt(run1.run.id).unwrap(),
        Some(RetainedSendAttempt {
            actor_instance: actor_a,
            once_name: once1.clone(),
        })
    );
    // Daemon 2 claims at PreSend and crashes before arm_retained_send.
    let run1_d2 = Accepted {
        agent: registry.agent(initial.agent.id).unwrap(),
        run: registry.agent_run(run1.run.id).unwrap(),
        created: true,
    };
    let claim_pre_send = registry
        .claim_agent_dispatch_staged(&run1_d2, &proof2, 13)
        .unwrap()
        .unwrap();
    assert_eq!(claim_pre_send.stage, ClaimStage::PreSend);

    // Daemon 3 restarts on the same boot with the SAME surviving actor_a:
    // retracts to UNSENT while preserving $.retained_send_attempt!
    let session3 = adopted_with(&proof3);
    assert!(
        registry
            .adopt_authenticated_agent_session(&[session2.clone()], &session3)
            .unwrap()
    );
    registry
        .interrupt_unproven_agent_runs_except(
            14,
            &Retained {
                current_proof: Some(proof3.clone()),
                allow_claim_recovery: true,
                adopted_chats: vec![AdoptedChat {
                    session: session3.clone(),
                    actor: Some(actor_a),
                }],
                holder_scan_ok: true,
                ..Retained::default()
            },
        )
        .unwrap();
    assert!(registry.agent_run_is_queued(run1.run.id).unwrap());
    assert_eq!(
        registry.retained_send_attempt(run1.run.id).unwrap(),
        Some(RetainedSendAttempt {
            actor_instance: actor_a,
            once_name: once1.clone(),
        })
    );

    // 2. Second crash at PreSend fails closed to State::Interrupted if the
    //    helper was replaced (actor_b), missing, or rebooted (cross-boot).
    let mut ack: Option<RunId> = None;
    // Finish run1 first so follow-ups can queue cleanly.
    let run1_reloaded = registry.agent_run(run1.run.id).unwrap();
    registry
        .update_agent_run(
            run1_reloaded.id,
            run1_reloaded.revision,
            Update::Finished {
                state: State::Cancelled,
                result: ResultSummary::default(),
            },
            15,
        )
        .unwrap();

    for (idx, case) in ["replaced_actor", "missing_helper", "cross_boot"]
        .into_iter()
        .enumerate()
    {
        let base_t = 20 + idx as u64 * 10;
        let accepted = registry
            .submit_agent_with_spec(
                &Origin::User,
                &follow_up(initial.agent.id, &format!("second-crash-{case}")),
                Selection::default(),
                ack,
                base_t,
            )
            .unwrap();
        let mut claim = registry
            .claim_agent_dispatch_staged(&accepted, &proof3, base_t + 1)
            .unwrap()
            .unwrap();
        let once =
            crate::host::chat::retained_actor::run_claim_name(accepted.run.id, claim.claim_id);
        assert_eq!(
            registry
                .arm_retained_send(accepted.run.id, &mut claim, actor_a, once.clone())
                .unwrap(),
            ClaimCas::Applied
        );
        // Retract to UNSENT with $.retained_send_attempt under proof2.
        registry
            .interrupt_unproven_agent_runs_except(
                base_t + 2,
                &Retained {
                    current_proof: Some(proof2.clone()),
                    allow_claim_recovery: true,
                    adopted_chats: vec![AdoptedChat {
                        session: session3.clone(),
                        actor: Some(actor_a),
                    }],
                    holder_scan_ok: true,
                    sending_verdicts: BTreeMap::from([(
                        (accepted.run.id, claim.claim_id),
                        RetainedSendVerdict::Untaken,
                    )]),
                    ..Retained::default()
                },
            )
            .unwrap();
        assert_eq!(
            registry.retained_send_attempt(accepted.run.id).unwrap(),
            Some(RetainedSendAttempt {
                actor_instance: actor_a,
                once_name: once,
            })
        );
        // Re-claim at PreSend on proof3 and crash before arm_retained_send.
        let reloaded = Accepted {
            agent: registry.agent(initial.agent.id).unwrap(),
            run: registry.agent_run(accepted.run.id).unwrap(),
            created: true,
        };
        let pre_send = registry
            .claim_agent_dispatch_staged(&reloaded, &proof3, base_t + 3)
            .unwrap()
            .unwrap();
        assert_eq!(pre_send.stage, ClaimStage::PreSend);

        let retained = match case {
            "replaced_actor" => Retained {
                current_proof: Some(proof2.clone()),
                allow_claim_recovery: true,
                adopted_chats: vec![AdoptedChat {
                    session: adopted_with(&proof2),
                    actor: Some(actor_b),
                }],
                holder_scan_ok: true,
                ..Retained::default()
            },
            "missing_helper" => Retained {
                current_proof: Some(proof2.clone()),
                allow_claim_recovery: true,
                adopted_chats: Vec::new(),
                holder_scan_ok: true,
                ..Retained::default()
            },
            "cross_boot" => Retained {
                current_proof: Some(reboot_proof.clone()),
                allow_claim_recovery: true,
                adopted_chats: Vec::new(),
                holder_scan_ok: true,
                ..Retained::default()
            },
            _ => unreachable!(),
        };
        registry
            .interrupt_unproven_agent_runs_except(base_t + 4, &retained)
            .unwrap();
        assert_eq!(
            registry.agent_run(accepted.run.id).unwrap().state,
            State::Interrupted,
            "2nd crash at PreSend case {case} must fail closed"
        );
        assert!(!registry.agent_run_is_queued(accepted.run.id).unwrap());
        ack = Some(accepted.run.id);
    }

    // 3. Defensive check: a PreLaunch claim carrying $.retained_send_attempt
    //    also fails closed instead of retracting via take_back_in.
    let unbound = registry
        .submit_agent(
            &Origin::User,
            &Submit {
                name: None,
                destination: request.destination.clone(),
                prompt: "Unbound pre-launch guard".into(),
                idempotency_key: "unbound-prelaunch".into(),
            },
            90,
        )
        .unwrap();
    let pre_launch = registry
        .claim_agent_dispatch_staged(&unbound, &proof1, 91)
        .unwrap()
        .unwrap();
    assert_eq!(pre_launch.stage, ClaimStage::PreLaunch);
    let synthetic_attempt = RetainedSendAttempt {
        actor_instance: actor_a,
        once_name: "run:synthetic".into(),
    };
    registry
        .db
        .execute(
            "UPDATE agent_runs SET request = json_set(request, '$.retained_send_attempt', json(?2)) WHERE id = ?1",
            params![unbound.run.id.to_string(), encode(&synthetic_attempt).unwrap()],
        )
        .unwrap();
    registry
        .interrupt_unproven_agent_runs_except(
            92,
            &Retained {
                current_proof: Some(proof2),
                allow_claim_recovery: true,
                holder_scan_ok: true,
                ..Retained::default()
            },
        )
        .unwrap();
    assert_eq!(
        registry.agent_run(unbound.run.id).unwrap().state,
        State::Interrupted
    );
}

#[test]
fn cancelling_or_failing_message_run_with_unconfirmed_retained_send_keeps_message_given() {
    use crate::agent_execution::mailbox::State as Mail;

    let (mut registry, _directory, request) = fixture();
    let proof1 = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot-1"),
        host_incarnation: HostIncarnation::new("d1"),
    };
    let proof2 = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot-1"),
        host_incarnation: HostIncarnation::new("d2"),
    };
    let initial = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let mut session = source();
    if let HostedSession::Chat(chat) = &mut session {
        chat.proof = Some(proof1.clone());
        chat.native_continuity = crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
    }
    registry
        .bind_agent(initial.agent.id, None, session.clone())
        .unwrap();
    registry.register_agent_authority(&session).unwrap();
    let started = registry
        .update_agent_run(
            initial.run.id,
            initial.run.revision,
            Update::Started {
                provider_key: "turn-0".into(),
            },
            2,
        )
        .unwrap();
    registry
        .update_agent_run(
            started.id,
            started.revision,
            Update::Finished {
                state: State::Succeeded,
                result: ResultSummary::default(),
            },
            3,
        )
        .unwrap();
    let actor_a = Uuid::new_v4();
    let mut adopted = session.clone();
    if let HostedSession::Chat(chat) = &mut adopted {
        chat.proof = Some(proof2.clone());
    }

    let hand = |reg: &mut Registry, body: &str, now: u64| {
        let msg = pending_message(reg, &session, body, now);
        let agent = reg.agent(initial.agent.id).unwrap();
        let MessageHandoff::Accepted(accepted) = hand_message(reg, &agent, &session, &msg, now + 1)
        else {
            panic!("expected pending message to become an accepted run");
        };
        assert_eq!(message_state(reg, &msg), Mail::Delivered);
        (msg, *accepted)
    };

    // 1. Control: normal PreSend failed via apply_run_update DOES return its message to Pending.
    let (msg_ctrl, run_ctrl) = hand(&mut registry, "Control pre-send", 10);
    let _claim_ctrl = registry
        .claim_agent_dispatch_staged(&run_ctrl, &proof1, 12)
        .unwrap()
        .unwrap();
    registry
        .update_agent_run(
            run_ctrl.run.id,
            run_ctrl.run.revision,
            Update::Finished {
                state: State::Failed,
                result: ResultSummary::default(),
            },
            13,
        )
        .unwrap();
    assert_eq!(message_state(&registry, &msg_ctrl), Mail::Pending);
    // Consume control message so subsequent handoffs aren't ordered behind it.
    registry
        .db
        .execute(
            "UPDATE messages SET state = 'delivered' WHERE id = ?1",
            [msg_ctrl.id.to_string()],
        )
        .unwrap();

    // 2. Armed SendingRetained cancelled OR failed via apply_run_update keeps message Delivered.
    for (idx, end_state) in [State::Cancelled, State::Failed].into_iter().enumerate() {
        let t = 20 + idx as u64 * 10;
        let (msg, accepted) = hand(&mut registry, &format!("SendingRetained-{idx}"), t);
        let mut claim = registry
            .claim_agent_dispatch_staged(&accepted, &proof1, t + 2)
            .unwrap()
            .unwrap();
        let once =
            crate::host::chat::retained_actor::run_claim_name(accepted.run.id, claim.claim_id);
        assert_eq!(
            registry
                .arm_retained_send(accepted.run.id, &mut claim, actor_a, once)
                .unwrap(),
            ClaimCas::Applied
        );
        registry
            .update_agent_run(
                accepted.run.id,
                accepted.run.revision,
                Update::Finished {
                    state: end_state,
                    result: ResultSummary::default(),
                },
                t + 3,
            )
            .unwrap();
        assert_eq!(
            message_state(&registry, &msg),
            Mail::Delivered,
            "SendingRetained message run ended with {end_state:?} must keep message given"
        );
    }

    // 3. Retracted UNSENT run with $.retained_send_attempt cancelled via apply_run_update
    //    keeps its message Delivered.
    let (msg_attempt_cancel, run_attempt_cancel) = hand(&mut registry, "Attempt cancel", 50);
    let mut claim_ac = registry
        .claim_agent_dispatch_staged(&run_attempt_cancel, &proof1, 52)
        .unwrap()
        .unwrap();
    let once_ac = crate::host::chat::retained_actor::run_claim_name(
        run_attempt_cancel.run.id,
        claim_ac.claim_id,
    );
    assert_eq!(
        registry
            .arm_retained_send(run_attempt_cancel.run.id, &mut claim_ac, actor_a, once_ac)
            .unwrap(),
        ClaimCas::Applied
    );
    registry
        .interrupt_unproven_agent_runs_except(
            53,
            &Retained {
                current_proof: Some(proof2.clone()),
                allow_claim_recovery: true,
                adopted_chats: vec![AdoptedChat {
                    session: adopted.clone(),
                    actor: Some(actor_a),
                }],
                holder_scan_ok: true,
                sending_verdicts: BTreeMap::from([(
                    (run_attempt_cancel.run.id, claim_ac.claim_id),
                    RetainedSendVerdict::Untaken,
                )]),
                ..Retained::default()
            },
        )
        .unwrap();
    assert!(
        registry
            .agent_run_is_queued(run_attempt_cancel.run.id)
            .unwrap()
    );
    let reloaded_ac = registry.agent_run(run_attempt_cancel.run.id).unwrap();
    registry
        .update_agent_run(
            reloaded_ac.id,
            reloaded_ac.revision,
            Update::Finished {
                state: State::Cancelled,
                result: ResultSummary::default(),
            },
            54,
        )
        .unwrap();
    assert_eq!(
        message_state(&registry, &msg_attempt_cancel),
        Mail::Delivered
    );

    // 4. Retracted UNSENT run with $.retained_send_attempt ended via
    //    end_agent_process(ProcessEnd::Closed) ALSO keeps its message Delivered.
    let (msg_attempt_close, run_attempt_close) = hand(&mut registry, "Attempt close", 60);
    let mut claim_cl = registry
        .claim_agent_dispatch_staged(&run_attempt_close, &proof1, 62)
        .unwrap()
        .unwrap();
    let once_cl = crate::host::chat::retained_actor::run_claim_name(
        run_attempt_close.run.id,
        claim_cl.claim_id,
    );
    assert_eq!(
        registry
            .arm_retained_send(run_attempt_close.run.id, &mut claim_cl, actor_a, once_cl)
            .unwrap(),
        ClaimCas::Applied
    );
    registry
        .interrupt_unproven_agent_runs_except(
            63,
            &Retained {
                current_proof: Some(proof2),
                allow_claim_recovery: true,
                adopted_chats: vec![AdoptedChat {
                    session: adopted,
                    actor: Some(actor_a),
                }],
                holder_scan_ok: true,
                sending_verdicts: BTreeMap::from([(
                    (run_attempt_close.run.id, claim_cl.claim_id),
                    RetainedSendVerdict::Untaken,
                )]),
                ..Retained::default()
            },
        )
        .unwrap();
    assert!(
        registry
            .agent_run_is_queued(run_attempt_close.run.id)
            .unwrap()
    );
    registry
        .end_agent_process(&session, 64, ProcessEnd::Closed, None)
        .unwrap();
    assert_eq!(
        registry.agent_run(run_attempt_close.run.id).unwrap().state,
        State::Cancelled
    );
    assert_eq!(
        message_state(&registry, &msg_attempt_close),
        Mail::Delivered
    );
}

#[test]
fn confirmed_update_lost_requeue_preserves_retained_send_attempt() {
    let (mut registry, _directory, request) = fixture();
    let proof1 = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot-1"),
        host_incarnation: HostIncarnation::new("d1"),
    };
    let proof2 = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot-1"),
        host_incarnation: HostIncarnation::new("d2"),
    };
    let initial = registry.submit_agent(&Origin::User, &request, 1).unwrap();
    let mut session = source();
    if let HostedSession::Chat(chat) = &mut session {
        chat.proof = Some(proof1.clone());
        chat.native_continuity = crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
    }
    registry
        .bind_agent(initial.agent.id, None, session.clone())
        .unwrap();
    let started = registry
        .update_agent_run(
            initial.run.id,
            initial.run.revision,
            Update::Started {
                provider_key: "turn-0".into(),
            },
            2,
        )
        .unwrap();
    registry
        .update_agent_run(
            started.id,
            started.revision,
            Update::Finished {
                state: State::Succeeded,
                result: ResultSummary::default(),
            },
            3,
        )
        .unwrap();

    let actor_a = Uuid::new_v4();
    let accepted = registry
        .submit_agent(
            &Origin::User,
            &follow_up(initial.agent.id, "upd-requeue"),
            10,
        )
        .unwrap();
    let mut claim = registry
        .claim_agent_dispatch_staged(&accepted, &proof1, 11)
        .unwrap()
        .unwrap();
    let once = crate::host::chat::retained_actor::run_claim_name(accepted.run.id, claim.claim_id);
    assert_eq!(
        registry
            .arm_retained_send(accepted.run.id, &mut claim, actor_a, once.clone())
            .unwrap(),
        ClaimCas::Applied
    );
    assert_eq!(
        registry
            .mark_update_suspension(initial.agent.id, 12)
            .unwrap(),
        Some(accepted.run.id)
    );
    // Settling lost with `retained.actors` containing `session` triggers
    // `Settler::Lost { requeue: true }` — which must preserve
    // `$.retained_send_attempt` instead of wiping it via `take_back_in`.
    registry
        .interrupt_unproven_agent_runs_except(
            13,
            &Retained {
                actors: vec![session],
                current_proof: Some(proof2),
                allow_claim_recovery: true,
                holder_scan_ok: true,
                ..Retained::default()
            },
        )
        .unwrap();
    assert!(registry.agent_run_is_queued(accepted.run.id).unwrap());
    assert_eq!(
        registry.retained_send_attempt(accepted.run.id).unwrap(),
        Some(RetainedSendAttempt {
            actor_instance: actor_a,
            once_name: once,
        })
    );
}

#[test]
fn waiting_and_resumed_run_updates_use_normal_sync_while_started_and_finished_stay_full() {
    let HostedSession::Chat(chat) = source_since_boot() else {
        unreachable!()
    };
    let (mut registry, _directory, mut request) = fixture();
    request.idempotency_key = "waiting-normal-sync".into();
    let submitted = registry.submit_agent(&Origin::User, &request, 10).unwrap();
    assert!(registry.claim_agent_dispatch(&submitted, 11).unwrap());
    registry
        .bind_agent(submitted.agent.id, None, HostedSession::Chat(chat.clone()))
        .unwrap();

    let sync_level = |registry: &Registry| -> i64 {
        registry
            .db
            .pragma_query_value(None, "synchronous", |row| row.get(0))
            .unwrap()
    };

    // Started must stay WAL synchronous=FULL.
    let before = crate::host::model::normal_sync_overrides();
    assert!(
        registry
            .record_native_agent_run(
                &chat,
                submitted.run.id,
                &Update::Started {
                    provider_key: "turn-1".into(),
                },
                12,
            )
            .unwrap()
    );
    assert_eq!(crate::host::model::normal_sync_overrides(), before);
    assert_eq!(sync_level(&registry), 2);

    // Waiting and Resumed toggle same-boot live status under NORMAL and restore FULL.
    let before = crate::host::model::normal_sync_overrides();
    assert!(
        registry
            .record_native_agent_run(&chat, submitted.run.id, &Update::Waiting, 13)
            .unwrap()
    );
    assert_eq!(crate::host::model::normal_sync_overrides(), before + 1);
    assert_eq!(sync_level(&registry), 2);

    let before = crate::host::model::normal_sync_overrides();
    assert!(
        registry
            .record_native_agent_run(&chat, submitted.run.id, &Update::Resumed, 14)
            .unwrap()
    );
    assert_eq!(crate::host::model::normal_sync_overrides(), before + 1);
    assert_eq!(sync_level(&registry), 2);

    // Finished must stay WAL synchronous=FULL.
    let before = crate::host::model::normal_sync_overrides();
    assert!(
        registry
            .record_native_agent_run(
                &chat,
                submitted.run.id,
                &Update::Finished {
                    state: State::Succeeded,
                    result: crate::agent_execution::ResultSummary::default(),
                },
                15,
            )
            .unwrap()
    );
    assert_eq!(crate::host::model::normal_sync_overrides(), before);
    assert_eq!(sync_level(&registry), 2);
}
