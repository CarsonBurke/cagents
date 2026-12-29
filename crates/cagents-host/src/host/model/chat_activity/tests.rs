use super::*;
use crate::{
    agent::Provider,
    agent_execution::{
        Destination, HostedSession, Placement, ResultSummary, Spec, State, Surface, Target, Update,
    },
    automations::{Definition, DirectoryIdentity, Occurrence, Schedule, SchedulePattern},
    model::{ChannelTitleSource, LaunchRecipe, ProjectKind, TerminalContinuity, TerminalSession},
    workspace_model::ModelEdit,
};

struct Fixture {
    _directory: tempfile::TempDir,
    registry: Registry,
    request: Submit,
    channel: ChannelId,
}

fn fixture() -> Fixture {
    let parent = std::env::temp_dir().canonicalize().unwrap();
    let directory = tempfile::tempdir_in(parent).unwrap();
    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    let repository = directory.path().to_owned();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: repository.clone(),
            name: "Activity fixture".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let channel = ChannelId::new();
    registry
        .apply(&ModelEdit::CreateChannel {
            id: channel,
            repository: repository.clone(),
            title: "Activity".into(),
            title_source: ChannelTitleSource::Manual,
            checkout: None,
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
            model: Some("haiku".into()),
            permission_mode: None,
            reasoning_effort: None,
        }),
        prompt: "# Task\n\nReview the race fix.\nThen test it".into(),
        idempotency_key: "first".into(),
    };
    Fixture {
        _directory: directory,
        registry,
        request,
        channel,
    }
}

fn terminal(id: TerminalId, recovery_origin: Option<TerminalId>) -> HostedSession {
    let launch = LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: Vec::new(),
        working_directory: "/fixture".into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    HostedSession::Terminal(TerminalSession {
        owned_codex_listener: None,
        recovery_origin,
        predecessor: None,
        id,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe: launch.clone(),
            last_exit: None,
        },
        launch,
        resume_hint: None,
        transcript_path: None,
    })
}

fn child(lineage: TerminalId) -> Origin {
    Origin::Child {
        parent: Lineage(lineage),
    }
}

#[test]
fn a_relaunched_chat_lists_every_agent_its_lineage_started_and_no_other() {
    let Fixture {
        mut registry,
        mut request,
        ..
    } = fixture();
    let first = TerminalId::new();
    registry
        .fresh_agent_authority(&terminal(first, None))
        .unwrap();
    let earlier = registry.submit_agent(&child(first), &request, 1).unwrap();
    let started = registry
        .update_agent_run(
            earlier.run.id,
            earlier.run.revision,
            Update::Started {
                provider_key: "turn".into(),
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
                result: ResultSummary {
                    text: "Fixed".into(),
                    ..Default::default()
                },
            },
            2,
        )
        .unwrap();
    registry
        .close_agent(&child(first), earlier.agent.id)
        .unwrap();

    // The chat relaunches; its successor starts another agent.
    let second = TerminalId::new();
    let lineage = registry
        .succeed(second, first, None, |_| false)
        .unwrap()
        .lineage;
    assert_eq!(lineage, Lineage(first));
    registry
        .fresh_agent_authority(&terminal(second, Some(first)))
        .unwrap();
    request.idempotency_key = "second".into();
    request.prompt = "Write the changelog".into();
    let later = registry.submit_agent(&child(first), &request, 3).unwrap();

    // A rival that could not take the lineage over starts its own.
    let rival = TerminalId::new();
    assert_eq!(
        registry
            .succeed(rival, first, None, |_| true)
            .unwrap()
            .lineage,
        Lineage(rival)
    );
    request.idempotency_key = "rival".into();
    let theirs = registry.submit_agent(&child(rival), &request, 4).unwrap();
    // A person's own agent is nobody's child.
    request.idempotency_key = "user".into();
    registry.submit_agent(&Origin::User, &request, 5).unwrap();

    for session in [first, second] {
        let lineage = registry.chat_lineage(session).unwrap();
        assert_eq!(lineage, Lineage(first));
        let (children, truncated) = registry.chat_children(lineage, 128).unwrap();
        assert!(!truncated);
        let ids: Vec<_> = children.iter().map(|child| child.agent.id).collect();
        assert_eq!(ids, [later.agent.id, earlier.agent.id], "newest first");
        assert!(children[1].agent.closed);
        assert_eq!(children[1].run.state, State::Succeeded);
        assert_eq!(children[1].run.result.text, "Fixed");
        assert_eq!(
            children[1].task.as_deref(),
            Some("# Task\n\nReview the race fix.\nThen test it")
        );
        assert_eq!(children[0].task.as_deref(), Some("Write the changelog"));
        assert_eq!(children[0].run.id, later.run.id);
    }
    let (newest, truncated) = registry.chat_children(Lineage(first), 1).unwrap();
    assert_eq!(newest.len(), 1);
    assert_eq!(newest[0].agent.id, later.agent.id);
    assert!(truncated, "an older agent was left out");
    assert!(!registry.chat_children(Lineage(first), 2).unwrap().1);
    let (rivals, _) = registry
        .chat_children(registry.chat_lineage(rival).unwrap(), 128)
        .unwrap();
    assert_eq!(rivals.len(), 1);
    assert_eq!(rivals[0].agent.id, theirs.agent.id);
    // A session no daemon registered is its own lineage, with no children.
    let stranger = TerminalId::new();
    assert_eq!(registry.chat_lineage(stranger).unwrap(), Lineage(stranger));
    assert!(
        registry
            .chat_children(Lineage(stranger), 128)
            .unwrap()
            .0
            .is_empty()
    );
}

#[test]
fn the_lineages_below_a_chat_are_those_of_every_agent_it_led_to() {
    let Fixture {
        mut registry,
        mut request,
        ..
    } = fixture();
    let lead = TerminalId::new();
    registry
        .fresh_agent_authority(&terminal(lead, None))
        .unwrap();
    let mut start = |registry: &mut Registry, parent: TerminalId, key: &str| {
        request.idempotency_key = key.into();
        let agent = registry
            .submit_agent(&child(parent), &request, 1)
            .unwrap()
            .agent
            .id;
        let session = TerminalId::new();
        registry
            .bind_agent(agent, None, terminal(session, None))
            .unwrap();
        (agent, session)
    };
    let (closed, first) = start(&mut registry, lead, "first");
    let (open, second) = start(&mut registry, lead, "second");
    let (_, third) = start(&mut registry, lead, "third");
    // One that an agent started counts, and one that another chat did not.
    let (_, fourth) = start(&mut registry, first, "fourth");
    start(&mut registry, TerminalId::new(), "stranger");
    // One still waiting to start has done nothing.
    request.idempotency_key = "waiting".into();
    registry.submit_agent(&child(lead), &request, 2).unwrap();
    registry
        .db
        .execute(
            "UPDATE agents SET closed = 1 WHERE id = ?1",
            [closed.to_string()],
        )
        .unwrap();
    // Relaunched, an agent keeps the lineage its work is saved under.
    registry
        .fresh_agent_authority(&terminal(second, None))
        .unwrap();
    let relaunched = TerminalId::new();
    drop(
        registry
            .succeed(relaunched, second, None, |_| false)
            .unwrap(),
    );
    registry
        .db
        .execute(
            "UPDATE agents SET session_id = ?2 WHERE id = ?1",
            [open.to_string(), relaunched.to_string()],
        )
        .unwrap();

    let below = |lineage, limit| registry.lineages_below(Lineage(lineage), limit).unwrap();
    let team = [third, second, first, fourth].map(Lineage);
    assert_eq!(below(lead, 512), team);
    assert_eq!(below(lead, 2), team[..2]);
    assert_eq!(below(lead, 0), []);
    assert_eq!(below(first, 512), [Lineage(fourth)]);
    assert_eq!(below(third, 512), []);
}

fn definition(fixture: &Fixture, name: &str, placement: Option<Placement>) -> Definition {
    let Destination::New(spec) = &fixture.request.destination else {
        unreachable!()
    };
    let mut agent = spec.clone();
    agent.target.placement = placement;
    Definition {
        name: name.into(),
        prompt: "Summarize the project".into(),
        agent,
        when: crate::automations::When::Schedule(Schedule {
            pattern: SchedulePattern::Daily { hour: 9, minute: 0 },
            timezone: "UTC".into(),
        }),
        builtin: None,
        bot: Default::default(),
        session_mode: Default::default(),
        reuse_minutes: None,
        account_chosen: false,
        command: None,
        precheck: None,
        visibility: None,
    }
}

fn identity() -> DirectoryIdentity {
    DirectoryIdentity {
        device: 1,
        inode: 2,
    }
}

fn next(due_ms: u64) -> Option<(Occurrence, crate::host::automations::target::Identity)> {
    Some((
        Occurrence {
            due_ms,
            local: "2026-12-11T09:00".into(),
        },
        identity().into(),
    ))
}

#[test]
fn a_chat_lists_the_automations_it_requested_runs_or_shares_a_channel_with() {
    let mut fixture = fixture();
    let first = TerminalId::new();
    fixture
        .registry
        .fresh_agent_authority(&terminal(first, None))
        .unwrap();
    let second = TerminalId::new();
    drop(
        fixture
            .registry
            .succeed(second, first, None, |_| false)
            .unwrap(),
    );

    // Requested by the chat's first session, approved by the person.
    let asked = definition(&fixture, "Asked for", None);
    let proposal = fixture
        .registry
        .propose_automation(
            uuid::Uuid::new_v4(),
            child(first),
            asked.clone(),
            asked,
            identity(),
            None,
            10,
        )
        .unwrap();
    let approved = fixture
        .registry
        .resolve_automation_proposal(&proposal, next(2_000), 11)
        .unwrap();
    let crate::automations::ProposalState::Approved {
        target: requested, ..
    } = approved.state
    else {
        panic!("{approved:?}")
    };
    assert_eq!(
        fixture.registry.automation(requested).unwrap().requested_by,
        Some(Lineage(first))
    );

    // Started in the chat's channel.
    let in_channel = fixture
        .registry
        .create_automation(
            definition(
                &fixture,
                "Same channel",
                Some(Placement::Channel(fixture.channel)),
            ),
            12,
            identity(),
        )
        .unwrap();
    fixture
        .registry
        .db
        .execute(
            "INSERT INTO session_channels(session, channel) VALUES (?1, ?2)",
            params![second.to_string(), fixture.channel.to_string()],
        )
        .unwrap();

    // Reuses an agent hosted in the chat's current session.
    let reused = fixture
        .registry
        .create_automation(definition(&fixture, "Reused", None), 13, identity())
        .unwrap();
    fixture.request.idempotency_key = "hosted".into();
    let hosted = fixture
        .registry
        .submit_agent(&Origin::Automation { id: reused.id }, &fixture.request, 14)
        .unwrap();
    fixture
        .registry
        .bind_agent(hosted.agent.id, None, terminal(second, Some(first)))
        .unwrap();

    // Reuses an agent the person started in the chat's earlier session.
    let reusing = fixture
        .registry
        .create_automation(definition(&fixture, "Reusing", None), 14, identity())
        .unwrap();
    fixture.request.idempotency_key = "earlier".into();
    let earlier = fixture
        .registry
        .submit_agent(&Origin::User, &fixture.request, 14)
        .unwrap();
    fixture
        .registry
        .bind_agent(earlier.agent.id, None, terminal(first, None))
        .unwrap();
    fixture
        .registry
        .db
        .execute(
            "UPDATE automations SET record = json_set(record, '$.reuse_agent', ?2) WHERE id = ?1",
            params![reusing.id.to_string(), earlier.agent.id.to_string()],
        )
        .unwrap();

    // Neither requested here, run here nor in its channel.
    let unrelated = fixture
        .registry
        .create_automation(definition(&fixture, "Elsewhere", None), 15, identity())
        .unwrap();
    // A person's own automation is requested by nobody.
    assert_eq!(unrelated.requested_by, None);

    for chat in [first, second] {
        let lineage = fixture.registry.chat_lineage(chat).unwrap();
        let related = fixture
            .registry
            .chat_automations(lineage, chat, None)
            .unwrap();
        assert!(!related.truncated);
        let related = related.automations;
        let rows: Vec<_> = related.iter().map(|row| (row.id, row.relation)).collect();
        // Ordered by relation, then by when each runs next.
        let mut runs_here = vec![
            (reused.id, Relation::RunsHere),
            (reusing.id, Relation::RunsHere),
        ];
        runs_here.sort_by_key(|(id, _)| *id);
        let mut expected = vec![(requested, Relation::Requested)];
        expected.extend(runs_here);
        expected.push((in_channel.id, Relation::Channel));
        assert_eq!(rows, expected, "{chat}");
        assert!(related[0].enabled);
        assert_eq!(related[0].next.as_ref().unwrap().due_ms, 2_000);
        assert_eq!(related[0].name, "Asked for");
    }

    // An agent session reads only its own project's.
    let lineage = Lineage(first);
    let scoped = |registry: &Registry, project: &std::path::Path| {
        registry
            .chat_automations(lineage, second, Some(project))
            .unwrap()
            .automations
            .iter()
            .map(|row| row.id)
            .collect::<Vec<_>>()
    };
    let project = fixture._directory.path().to_owned();
    assert_eq!(scoped(&fixture.registry, &project).len(), 4);
    fixture
        .registry
        .db
        .execute(
            "UPDATE automations SET repository = '/elsewhere' WHERE id = ?1",
            [in_channel.id.to_string()],
        )
        .unwrap();
    assert!(!scoped(&fixture.registry, &project).contains(&in_channel.id));
    assert_eq!(
        scoped(&fixture.registry, std::path::Path::new("/elsewhere")),
        [in_channel.id]
    );

    // Another lineage relates to none of them.
    let other = TerminalId::new();
    assert!(
        fixture
            .registry
            .chat_automations(Lineage(other), other, None)
            .unwrap()
            .automations
            .is_empty()
    );
}

/// A run held for its account changes alone, without the automation whose
/// summary was saved while it ran.
#[test]
fn a_run_held_for_its_account_is_not_listed_as_running() {
    use crate::{
        automations::{FiringState, Trigger},
        host::model::automations::{AccountWait, firing_waits},
    };
    let fixture = fixture();
    let definition = definition(&fixture, "Held", None);
    let mut registry = fixture.registry;
    let chat = TerminalId::new();
    registry
        .fresh_agent_authority(&terminal(chat, None))
        .unwrap();
    let automation = registry
        .create_automation(definition, 10, identity())
        .unwrap();
    let started = registry
        .claim_automation(
            automation.id,
            automation.execution_revision,
            None,
            Trigger::Manual {
                request: uuid::Uuid::new_v4(),
            },
            None,
            true,
            None,
            11,
        )
        .unwrap()
        .accepted
        .unwrap();
    registry
        .bind_agent(started.agent.id, None, terminal(chat, None))
        .unwrap();
    let run = registry
        .update_agent_run(
            started.run.id,
            started.run.revision,
            Update::Started {
                provider_key: "turn".into(),
            },
            12,
        )
        .unwrap();
    registry.reconcile_automation_run(run.id, 12).unwrap();
    let listed = |registry: &Registry| {
        let related = registry
            .chat_automations(Lineage(chat), chat, None)
            .unwrap();
        assert_eq!(related.automations.len(), 1);
        let row = &related.automations[0];
        assert_eq!(row.id, automation.id);
        assert!(row.active_firing.is_some());
        row.last_state
    };
    assert_eq!(listed(&registry), Some(FiringState::Running));

    let wait = AccountWait {
        why: "Waiting for usage: Work is out until Friday.".into(),
        sign_in: None,
    };
    let tx = registry.db.transaction().unwrap();
    assert!(firing_waits(&tx, &run, &wait, 13).unwrap());
    tx.commit().unwrap();
    assert_eq!(listed(&registry), Some(FiringState::Accepted));
}

#[test]
fn an_automation_saved_before_requested_by_still_loads() {
    let fixture = fixture();
    let mut registry = fixture.registry;
    let automation = registry
        .create_automation(
            {
                let Destination::New(spec) = &fixture.request.destination else {
                    unreachable!()
                };
                Definition {
                    name: "Legacy".into(),
                    prompt: "Summarize".into(),
                    agent: spec.clone(),
                    when: crate::automations::When::Schedule(Schedule {
                        pattern: SchedulePattern::Hourly { minute: 5 },
                        timezone: "UTC".into(),
                    }),
                    builtin: None,
                    bot: Default::default(),
                    session_mode: Default::default(),
                    reuse_minutes: None,
                    account_chosen: false,
                    command: None,
                    precheck: None,
                    visibility: None,
                }
            },
            1,
            identity(),
        )
        .unwrap();
    let record: String = registry
        .db
        .query_row(
            "SELECT record FROM automations WHERE id = ?1",
            [automation.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    // Nothing is written for an automation nobody requested, so older
    // daemons read the same record.
    assert!(!record.contains("requested_by"), "{record}");
    let mut legacy: serde_json::Value = serde_json::from_str(&record).unwrap();
    legacy.as_object_mut().unwrap().remove("requested_by");
    registry
        .db
        .execute(
            "UPDATE automations SET record = ?2 WHERE id = ?1",
            params![automation.id.to_string(), legacy.to_string()],
        )
        .unwrap();
    assert_eq!(registry.automation(automation.id).unwrap(), automation);
}
