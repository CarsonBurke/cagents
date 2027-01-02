use super::*;
use crate::{
    agent::Provider,
    agent_execution::{
        Destination, HostedSession, Lineage, Placement, Spec, Submit, Surface, Target, Update,
    },
    commands::{Accepts, Accounts, Definition, RoutingReason, Variant},
    host::model::Led,
    model::{ProjectKind, TerminalId},
    workspace_model::ModelEdit,
};

struct Fixture {
    _directory: tempfile::TempDir,
    registry: Registry,
    project: PathBuf,
    command: Uuid,
    subject: Subject,
}

impl Fixture {
    fn new() -> Self {
        let directory = crate::test_fixture::tempdir().unwrap();
        let project = directory.path().canonicalize().unwrap();
        let mut registry = Registry::at(&project.join("workspace.sqlite3")).unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: project.clone(),
                name: "Fixture".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        let command = Uuid::new_v4();
        registry
            .create_command(
                command,
                Definition {
                    name: "Read PR".into(),
                    description: String::new(),
                    accepts: Accepts::PullRequest,
                    prompt: "Read {{pr.url}} and {{input}}".into(),
                    input_label: Some("Read for".into()),
                    variants: vec![Variant {
                        provider: Provider::Claude,
                        model: None,
                        reasoning_effort: None,
                        permission_mode: None,
                    }],
                    accounts: Accounts::Auto,
                    session: Session::Foreground,
                },
            )
            .unwrap();
        let subject = Subject {
            kind: SubjectKind::PullRequest,
            repository: Some(GitHubRepoKey::new("github.com", None, "Team", "Project").unwrap()),
            number: 12,
        };
        Self {
            _directory: directory,
            registry,
            project,
            command,
            subject,
        }
    }

    fn request(&self) -> RunRequest {
        RunRequest {
            command: self.command,
            revision: 1,
            subject: Some(self.subject.clone()),
            input: Some("correctness".into()),
            project: None,
            agent: None,
            account: None,
            idempotency_key: Uuid::new_v4(),
        }
    }

    fn submit(
        &mut self,
        origin: &Origin,
        request: &RunRequest,
        now_ms: u64,
    ) -> Result<AcceptedCommand, SubmissionError> {
        let resolved = request.subject.as_ref().unwrap();
        let route = RoutingDecision {
            provider: Provider::Claude,
            account: "claude/system".parse().unwrap(),
            model: None,
            effort: None,
            variant_index: 0,
            window: None,
            reason: RoutingReason::SelectedAccount,
            refused: Vec::new(),
        };
        self.registry.submit_command_agent(
            origin,
            &execution(&self.project, request.agent, request.idempotency_key),
            None,
            None,
            Led::default(),
            &Prepared {
                request,
                subject: Some(resolved),
                project: &self.project,
                place: &self.project,
                session: Session::Background,
                routing: Some(&route),
                unlisted: Some("Claude Code doesn't list high effort."),
                continued_in_background: true,
                remember_project: resolved.repository.as_ref(),
                existing_ceilings: &[],
            },
            now_ms,
        )
    }
}

fn execution(project: &Path, agent: Option<crate::model::AgentId>, key: Uuid) -> Submit {
    Submit {
        name: None,
        destination: match agent {
            Some(agent) => Destination::Existing(agent),
            None => Destination::New(Spec {
                provider: Provider::Claude,
                account: None,
                target: Target {
                    repository: project.to_owned(),
                    directory: project.to_owned(),
                    placement: None,
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            }),
        },
        prompt: "Read a fixture".into(),
        idempotency_key: key.to_string(),
    }
}

fn child() -> Origin {
    Origin::Child {
        parent: Lineage(TerminalId::new()),
    }
}

#[test]
fn retries_and_duplicate_aliases_keep_their_first_run_after_settlement_and_removal() {
    let mut fixture = Fixture::new();
    let first = fixture.request();
    let mut alias = fixture.request();
    let repo = alias.subject.as_mut().unwrap().repository.as_mut().unwrap();
    repo.owner.make_ascii_lowercase();
    repo.name.make_ascii_lowercase();
    let third = fixture.request();
    let user = Origin::User;

    assert!(
        fixture
            .registry
            .in_progress_command_run(&user, &alias, &fixture.project, alias.subject.as_ref())
            .unwrap()
            .is_none()
    );

    let fresh = fixture.submit(&user, &first, 10).unwrap();
    let accepted = fresh.accepted.unwrap();
    let id = accepted.run.id;
    let RunOutcome::ContinuedInBackground(summary) = fresh.outcome else {
        panic!("Expected the foreground fallback");
    };
    assert_eq!(summary.id, id);
    assert_eq!(summary.session, Session::Background);
    assert_eq!(summary.routing.unwrap().account.as_str(), "claude/system");
    assert_eq!(
        summary.unlisted.as_deref(),
        Some("Claude Code doesn't list high effort.")
    );
    assert_eq!(summary.provenance.command, fixture.command);
    assert_eq!(summary.provenance.revision, 1);
    assert_eq!(summary.input, first.input);
    assert!(
        fixture
            .registry
            .agent_request(id)
            .unwrap()
            .idempotency_key
            .starts_with(COMMAND_RUN_KEY)
    );

    let duplicate = fixture.submit(&user, &alias, 11).unwrap();
    assert!(duplicate.accepted.is_none());
    assert!(matches!(duplicate.outcome, RunOutcome::AlreadyRunning(run) if run.id == id));
    assert!(matches!(
        fixture
            .registry
            .in_progress_command_run(&user, &third, &fixture.project, third.subject.as_ref())
            .unwrap(),
        Some(RunOutcome::AlreadyRunning(run)) if run.id == id
    ));
    assert_eq!(
        fixture.registry.commands(None, 1).unwrap()[0].last_run_at,
        Some(10)
    );

    let mut different = fixture.request();
    different.input = Some("performance".into());
    assert!(
        fixture
            .registry
            .in_progress_command_run(
                &user,
                &different,
                &fixture.project,
                different.subject.as_ref()
            )
            .unwrap()
            .is_none()
    );
    let different_run = fixture
        .submit(&user, &different, 12)
        .unwrap()
        .accepted
        .unwrap();
    assert_ne!(different_run.run.id, id);
    assert_eq!(
        fixture.registry.commands(None, 1).unwrap()[0].last_run_at,
        Some(12)
    );
    different.idempotency_key = Uuid::new_v4();
    let duplicate = fixture.submit(&user, &different, 13).unwrap();
    assert!(duplicate.accepted.is_none());
    assert!(matches!(
        duplicate.outcome,
        RunOutcome::AlreadyRunning(run) if run.id == different_run.run.id
    ));

    let started = fixture
        .registry
        .update_agent_run(
            id,
            accepted.run.revision,
            Update::Started {
                provider_key: "fixture-turn".into(),
            },
            13,
        )
        .unwrap();
    let waiting = fixture
        .registry
        .update_agent_run(id, started.revision, Update::Waiting, 14)
        .unwrap();
    assert!(matches!(
        fixture
            .registry
            .replay_command_run(&user, &first)
            .unwrap(),
        Some(RunOutcome::Replayed(run)) if run.id == id && run.state == State::Waiting
    ));
    fixture
        .registry
        .update_agent_run(
            id,
            waiting.revision,
            Update::Finished {
                state: State::Succeeded,
                result: Default::default(),
            },
            15,
        )
        .unwrap();

    let mut reopened = fixture.registry.execution_connection().unwrap();
    for request in [&first, &alias, &third] {
        assert!(matches!(
            reopened.replay_command_run(&user, request).unwrap(),
            Some(RunOutcome::Replayed(run)) if run.id == id && run.state == State::Succeeded
        ));
    }
    alias.input = Some("a different input".into());
    assert_eq!(
        reopened.replay_command_run(&user, &alias).unwrap_err(),
        RunError::IdempotencyConflict
    );

    let next = fixture.request();
    let next_run = fixture.submit(&user, &next, 16).unwrap().accepted.unwrap();
    assert_ne!(next_run.run.id, id);
    let mut edited = reopened.command(fixture.command).unwrap().definition;
    edited.description = "A new description".into();
    reopened
        .edit_command(Uuid::new_v4(), fixture.command, 1, edited)
        .unwrap();
    let stale = fixture.request();
    assert!(matches!(
        fixture.submit(&user, &stale, 17),
        Err(SubmissionError::Run(RunError::CommandChanged {
            current_revision: 2
        }))
    ));
    reopened.remove_command(fixture.command, 2).unwrap();
    let after_removal = fixture.request();
    assert!(matches!(
        fixture.submit(&user, &after_removal, 18),
        Err(SubmissionError::Run(RunError::CommandUnavailable { command })) if command == fixture.command
    ));
    assert_eq!(
        reopened.command_run(&user, id).unwrap().execution.state,
        State::Succeeded
    );
    assert!(matches!(
        reopened.replay_command_run(&user, &first).unwrap(),
        Some(RunOutcome::Replayed(run)) if run.id == id
    ));
}

#[test]
fn history_and_exact_replay_accept_records_without_new_routing_fields() {
    let mut fixture = Fixture::new();
    let mut request = fixture.request();
    let user = Origin::User;
    let accepted = fixture.submit(&user, &request, 10).unwrap();
    let RunOutcome::ContinuedInBackground(mut expected) = accepted.outcome else {
        panic!("expected a background run");
    };
    expected.unlisted = None;
    fixture
        .registry
        .db
        .execute(
            "UPDATE command_runs SET record=json_remove(
                 record, '$.routing.effort', '$.routing.variant_index',
                 '$.routing.window', '$.routing.refused', '$.unlisted'
             ) WHERE run=?1",
            [expected.id.to_string()],
        )
        .unwrap();
    fixture
        .registry
        .db
        .execute(
            "UPDATE command_run_receipts SET submitted=json_remove(submitted, '$.account')
             WHERE run=?1",
            [expected.id.to_string()],
        )
        .unwrap();

    let reopened = fixture.registry.execution_connection().unwrap();
    assert_eq!(
        reopened.command_run(&user, expected.id).unwrap().summary,
        expected
    );
    assert_eq!(
        reopened.replay_command_run(&user, &request).unwrap(),
        Some(RunOutcome::Replayed(expected))
    );
    request.account = Some("claude/system".parse().unwrap());
    assert_eq!(
        reopened.replay_command_run(&user, &request).unwrap_err(),
        RunError::IdempotencyConflict
    );
}

#[test]
fn refusals_leave_no_agent_run_channel_receipt_or_remembered_project() {
    let mut fixture = Fixture::new();
    let request = fixture.request();
    let repo = fixture.subject.repository.as_ref().unwrap().clone();
    fixture
        .registry
        .db
        .execute_batch(
            "CREATE TEMP TRIGGER refuse_command_receipt BEFORE INSERT ON main.command_run_receipts
             BEGIN SELECT RAISE(ABORT, 'fixture refused command receipt'); END;",
        )
        .unwrap();
    assert!(matches!(
        fixture.submit(&Origin::User, &request, 12),
        Err(SubmissionError::Run(RunError::Unavailable(error)))
            if error.contains("fixture refused command receipt")
    ));
    let model = fixture.registry.model().unwrap();
    assert!(model.agents.is_empty());
    assert!(model.channels.is_empty());
    assert_eq!(
        fixture.registry.command_project_default(&repo).unwrap(),
        None
    );
    assert!(
        fixture
            .registry
            .replay_command_run(&Origin::User, &request)
            .unwrap()
            .is_none()
    );
    assert!(
        fixture
            .registry
            .command_run_history(&Origin::User, fixture.command, None, 10)
            .unwrap()
            .is_empty()
    );

    fixture
        .registry
        .db
        .execute_batch("DROP TRIGGER refuse_command_receipt")
        .unwrap();
    assert!(
        fixture
            .submit(&Origin::User, &request, 13)
            .unwrap()
            .accepted
            .is_some()
    );
    assert_eq!(
        fixture.registry.command_project_default(&repo).unwrap(),
        Some(fixture.project)
    );
}

#[test]
fn active_run_and_retry_keys_do_not_cross_session_authority() {
    let mut fixture = Fixture::new();
    let first = child();
    let second = child();
    let request = fixture.request();
    let one = fixture
        .submit(&first, &request, 11)
        .unwrap()
        .accepted
        .unwrap()
        .run
        .id;
    assert_eq!(
        fixture
            .registry
            .command_project_default(fixture.subject.repository.as_ref().unwrap())
            .unwrap(),
        None
    );
    assert!(
        fixture
            .registry
            .replay_command_run(&second, &request)
            .unwrap()
            .is_none()
    );
    let two = fixture
        .submit(&second, &request, 12)
        .unwrap()
        .accepted
        .unwrap()
        .run
        .id;
    assert_ne!(one, two);
    assert!(fixture.registry.command_run(&first, two).is_err());
    let own = fixture
        .registry
        .command_run_history(&first, fixture.command, None, 25)
        .unwrap();
    assert_eq!(
        own.iter().map(|summary| summary.id).collect::<Vec<_>>(),
        [one]
    );
    let user = fixture
        .registry
        .command_run_history(&Origin::User, fixture.command, None, 1)
        .unwrap();
    assert_eq!(user[0].id, two);
    let after = HistoryCursor {
        accepted_ms: user[0].accepted_ms,
        run: user[0].id,
    };
    let more = fixture
        .registry
        .command_run_history(&Origin::User, fixture.command, Some(after), 1)
        .unwrap();
    assert_eq!(more[0].id, one);
    assert_eq!(
        fixture
            .registry
            .command_run(&Origin::User, two)
            .unwrap()
            .summary
            .origin,
        second
    );
}

#[test]
fn an_existing_agent_must_still_be_in_the_resolved_project_at_acceptance() {
    let mut fixture = Fixture::new();
    let user = Origin::User;
    let other = fixture.project.join("other");
    std::fs::create_dir(&other).unwrap();
    fixture
        .registry
        .apply(&ModelEdit::OpenProject {
            repository: other.clone(),
            name: "Other".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let first = execution(&other, None, Uuid::new_v4());
    let agent = fixture
        .registry
        .submit_agent(&user, &first, 10)
        .unwrap()
        .agent
        .id;
    let mut request = fixture.request();
    request.agent = Some(agent);
    assert!(matches!(
        fixture.submit(&user, &request, 11),
        Err(SubmissionError::Run(RunError::InvalidRequest(_)))
    ));
    let runs = fixture.registry.unfinished_agent_runs(agent).unwrap();
    assert_eq!(runs.len(), 1);
    assert!(
        fixture
            .registry
            .replay_command_run(&user, &request)
            .unwrap()
            .is_none()
    );

    fixture
        .registry
        .apply(&ModelEdit::CloseProject {
            repository: fixture.project.clone(),
        })
        .unwrap();
    request.agent = None;
    assert!(matches!(
        fixture.submit(&user, &request, 12),
        Err(SubmissionError::Run(RunError::ProjectClosed { project })) if project == fixture.project
    ));
}

#[test]
fn an_existing_agents_queued_run_keeps_the_permission_ceilings_for_dispatch() {
    let mut fixture = Fixture::new();
    let owner = child();
    let execution = execution(&fixture.project, None, Uuid::new_v4());
    let first = fixture
        .registry
        .submit_agent(&owner, &execution, 10)
        .unwrap();
    let mut request = fixture.request();
    request.agent = Some(first.agent.id);
    let ceilings = [StatedCeiling {
        provider: Some(Provider::Claude),
        mode: Some("default".into()),
    }];
    let prepared = Prepared {
        request: &request,
        subject: request.subject.as_ref(),
        project: &fixture.project,
        place: &fixture.project,
        session: Session::Foreground,
        routing: None,
        unlisted: None,
        continued_in_background: false,
        remember_project: None,
        existing_ceilings: &ceilings,
    };
    let mut execution = execution;
    execution.destination = Destination::Existing(first.agent.id);
    let queued = fixture
        .registry
        .submit_command_agent(
            &owner,
            &execution,
            None,
            None,
            Led::default(),
            &prepared,
            11,
        )
        .unwrap()
        .accepted
        .unwrap()
        .run;
    let reopened = fixture.registry.execution_connection().unwrap();
    assert_eq!(
        reopened.command_existing_ceilings(queued.id).unwrap(),
        Some(ceilings.to_vec())
    );
    assert_eq!(
        reopened.command_existing_ceilings(first.run.id).unwrap(),
        None
    );
}

#[test]
fn context_free_commands_in_two_existing_agents_have_distinct_subjects() {
    use crate::model::AgentId;

    let fixture = Fixture::new();
    let key_for = |agent| {
        let request = RunRequest {
            subject: None,
            input: None,
            agent,
            ..fixture.request()
        };
        subject_key(&fixture.project, None, &request).unwrap()
    };
    let first = AgentId::new();
    let second = AgentId::new();
    assert_ne!(key_for(Some(first)), key_for(Some(second)));
    assert_ne!(key_for(Some(first)), key_for(None));
}

#[test]
fn downgrade_preserves_command_history_and_receipts_without_redispatch() {
    let mut fixture = Fixture::new();
    let user = Origin::User;
    let first = fixture.request();
    let alias = fixture.request();
    let mut queued = fixture.request();
    queued.input = Some("another subject".into());
    let first_run = fixture
        .submit(&user, &first, 10)
        .unwrap()
        .accepted
        .unwrap()
        .run;
    assert!(
        fixture
            .submit(&user, &alias, 11)
            .unwrap()
            .accepted
            .is_none()
    );
    let queued_run = fixture
        .submit(&user, &queued, 12)
        .unwrap()
        .accepted
        .unwrap()
        .run;
    fixture
        .registry
        .update_agent_run(
            first_run.id,
            first_run.revision,
            Update::Started {
                provider_key: "provider-turn".into(),
            },
            13,
        )
        .unwrap();

    let edit_key = Uuid::new_v4();
    let mut definition = fixture
        .registry
        .command(fixture.command)
        .unwrap()
        .definition;
    definition.description = "Revised command".into();
    let revision = fixture
        .registry
        .edit_command(edit_key, fixture.command, 1, definition.clone())
        .unwrap();
    let database = fixture.project.join("workspace.sqlite3");
    drop(fixture.registry);

    // A second downgrade must keep the runs archived at the first boundary.
    assert!(Registry::downgrade_at(&database, 44).unwrap().is_some());
    assert_eq!(Registry::downgrade_at(&database, 44).unwrap(), None);
    assert_eq!(Registry::downgrade_at(&database, 42).unwrap(), Some(44));

    let older = Connection::open(&database).unwrap();
    older.pragma_update(None, "foreign_keys", true).unwrap();
    let states = |id: RunId| {
        older
            .query_row(
                "SELECT state, json_extract(record, '$.state') FROM agent_runs WHERE id=?1",
                [id.to_string()],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .unwrap()
    };
    assert_eq!(
        states(first_run.id),
        ("interrupted".into(), "Interrupted".into())
    );
    assert_eq!(
        states(queued_run.id),
        ("cancelled".into(), "Cancelled".into())
    );
    older
        .execute(
            "UPDATE agent_runs SET revision=revision+1,
             record=json_set(record, '$.revision', revision+1, '$.result.text', 'older result')
         WHERE id=?1",
            [first_run.id.to_string()],
        )
        .unwrap();
    older
        .execute(
            "DELETE FROM agent_runs WHERE id=?1",
            [queued_run.id.to_string()],
        )
        .unwrap();
    drop(older);

    let mut registry = Registry::at(&database).unwrap();
    assert_eq!(
        registry
            .edit_command(edit_key, fixture.command, 1, definition)
            .unwrap(),
        revision
    );
    for (request, id, state) in [
        (&first, first_run.id, State::Interrupted),
        (&alias, first_run.id, State::Interrupted),
        (&queued, queued_run.id, State::Cancelled),
    ] {
        assert!(matches!(
            registry.replay_command_run(&user, request).unwrap(),
            Some(RunOutcome::Replayed(run)) if run.id == id && run.state == state
        ));
        assert!(!registry.agent_run_is_queued(id).unwrap());
    }
    assert_eq!(
        registry
            .command_run(&user, first_run.id)
            .unwrap()
            .execution
            .result
            .text,
        "older result"
    );
    assert_eq!(
        registry
            .command_run_history(&user, fixture.command, None, 10)
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn a_command_runs_in_each_worktree_and_numbers_agents_of_one_name() {
    let mut fixture = Fixture::new();
    let command = Uuid::new_v4();
    let definition = Definition {
        name: "Tidy".into(),
        description: String::new(),
        accepts: Accepts::Nothing,
        prompt: "Tidy up".into(),
        input_label: None,
        variants: vec![Variant {
            provider: Provider::Claude,
            model: None,
            reasoning_effort: None,
            permission_mode: None,
        }],
        accounts: Accounts::Auto,
        session: Session::Background,
    };
    fixture
        .registry
        .create_command(command, definition)
        .unwrap();
    let mut run = |place: &Path| {
        let request = RunRequest {
            command,
            revision: 1,
            subject: None,
            input: None,
            project: None,
            agent: None,
            account: None,
            idempotency_key: Uuid::new_v4(),
        };
        fixture
            .registry
            .submit_command_agent(
                &Origin::User,
                &Submit {
                    name: Some("tidy".into()),
                    ..execution(&fixture.project, None, request.idempotency_key)
                },
                None,
                None,
                Led::default(),
                &Prepared {
                    request: &request,
                    subject: None,
                    project: &fixture.project,
                    place,
                    session: Session::Background,
                    routing: None,
                    unlisted: None,
                    continued_in_background: false,
                    remember_project: None,
                    existing_ceilings: &[],
                },
                10,
            )
            .unwrap()
    };
    let here = PathBuf::from("/work/here");
    let first = run(&here).accepted.unwrap().agent;
    assert_eq!(first.name.as_deref(), Some("tidy"));
    let there = run(Path::new("/work/there")).accepted.unwrap().agent;
    assert_eq!(there.name.as_deref(), Some("tidy-2"));
    assert!(matches!(
        run(&here).outcome,
        RunOutcome::AlreadyRunning(run) if run.agent == first.id
    ));
}

/// The tab of an agent a saved command started says which command and what it
/// runs on, not how the prompt made from them opens.
#[test]
fn an_agent_a_command_started_is_named_by_the_command() {
    let mut fixture = Fixture::new();
    let request = fixture.request();
    let agent = fixture
        .submit(&Origin::User, &request, 10)
        .unwrap()
        .accepted
        .unwrap()
        .agent;
    let named = |registry: &Registry| registry.agent_labels().unwrap();
    assert_eq!(
        named(&fixture.registry),
        [(agent.id, "Read PR · PR #12 · correctness".into())]
    );
    // So is the channel made for it.
    let Placement::Channel(channel) = agent.placement else {
        panic!("placed nowhere, it gets a channel: {:?}", agent.placement);
    };
    let title: String = fixture
        .registry
        .db
        .query_row(
            "SELECT title FROM channels WHERE id = ?1",
            [channel.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(title, "Read PR · PR #12 · correctness");
    // Every listing and notification agrees with the tab.
    let session = HostedSession::Chat(crate::chat::Session {
        native_continuity: Default::default(),
        id: TerminalId::new(),
        launch: crate::chat::Launch {
            provider: Provider::Claude,
            recipe: crate::model::LaunchRecipe {
                program: "claude".into(),
                arguments: Vec::new(),
                working_directory: fixture.project.clone(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: Some(Uuid::new_v4().to_string()),
            draft_model: None,
        },
        proof: Some(crate::model::HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("host"),
            boot_id: crate::model::BootId::new("boot"),
            host_incarnation: crate::model::HostIncarnation::new("old"),
        }),
        terminal: None,
        owned_codex_listener: None,
    });
    fixture
        .registry
        .reserve_agent_launch(agent.id, &session)
        .unwrap();
    assert!(fixture.registry.has_given_name(session.id()).unwrap());
    fixture
        .registry
        .bind_agent(agent.id, None, session.clone())
        .unwrap();
    assert!(fixture.registry.has_given_name(session.id()).unwrap());
    assert_eq!(
        fixture
            .registry
            .saved_names(session.id())
            .unwrap()
            .name(Some("A provider's title")),
        Some("Read PR · PR #12 · correctness".into())
    );

    // The command's later name is not what this one was started as.
    let mut renamed = fixture
        .registry
        .command(fixture.command)
        .unwrap()
        .definition;
    renamed.name = "Read closely".into();
    fixture
        .registry
        .edit_command(Uuid::new_v4(), fixture.command, 1, renamed)
        .unwrap();
    assert_eq!(
        named(&fixture.registry),
        [(agent.id, "Read PR · PR #12 · correctness".into())]
    );
}

#[test]
fn a_command_on_no_item_is_told_apart_by_what_was_typed() {
    let issue = Subject {
        kind: SubjectKind::Issue,
        repository: None,
        number: 7,
    };
    assert_eq!(title("Triage", Some(&issue), None), "Triage · Issue #7");
    assert_eq!(
        title("Ask the codebase", None, Some("Explain the tile cache")),
        "Ask the codebase · Explain the tile cache"
    );
    assert_eq!(title("Tidy up", None, None), "Tidy up");
}

/// A command sent to an agent already working leaves its name alone.
#[test]
fn a_command_given_to_an_agent_does_not_rename_it() {
    let mut fixture = Fixture::new();
    let agent = fixture
        .registry
        .submit_agent(
            &Origin::User,
            &execution(&fixture.project, None, Uuid::new_v4()),
            5,
        )
        .unwrap()
        .agent;
    let mut request = fixture.request();
    request.agent = Some(agent.id);
    fixture.submit(&Origin::User, &request, 10).unwrap();
    assert_eq!(
        fixture.registry.agent_labels().unwrap(),
        [(agent.id, "Read a fixture".into())]
    );
}

#[test]
fn command_run_reports_waiting_for_slot_and_interrupted_holders() {
    let mut fixture = Fixture::new();
    fixture
        .registry
        .use_concurrency(crate::agent_execution::concurrency::Setting::fixed(1));
    let other = child();
    let holder = fixture
        .registry
        .submit_agent(
            &other,
            &execution(&fixture.project, None, Uuid::new_v4()),
            5,
        )
        .unwrap();
    let session = HostedSession::Chat(crate::chat::Session {
        native_continuity: Default::default(),
        id: TerminalId::new(),
        launch: crate::chat::Launch {
            provider: Provider::Claude,
            recipe: crate::model::LaunchRecipe {
                program: "claude".into(),
                arguments: Vec::new(),
                working_directory: fixture.project.clone(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: Some(Uuid::new_v4().to_string()),
            draft_model: None,
        },
        proof: Some(crate::model::HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("host"),
            boot_id: crate::model::current_boot_id().unwrap(),
            host_incarnation: crate::model::HostIncarnation::new("current"),
        }),
        terminal: None,
        owned_codex_listener: None,
    });
    fixture
        .registry
        .reserve_agent_launch(holder.agent.id, &session)
        .unwrap();
    fixture
        .registry
        .bind_agent(holder.agent.id, None, session)
        .unwrap();
    let holder_started = fixture
        .registry
        .update_agent_run(
            holder.run.id,
            holder.run.revision,
            Update::Started {
                provider_key: "turn-holder".into(),
            },
            6,
        )
        .unwrap();
    fixture
        .registry
        .update_agent_run(
            holder.run.id,
            holder_started.revision,
            Update::Finished {
                state: State::Interrupted,
                result: Default::default(),
            },
            7,
        )
        .unwrap();

    let request = fixture.request();
    let accepted = fixture.submit(&Origin::User, &request, 10).unwrap();
    let (RunOutcome::Started(summary) | RunOutcome::ContinuedInBackground(summary)) =
        accepted.outcome
    else {
        panic!("expected started outcome");
    };
    let expected_slots = SlotOccupancy {
        running: 1,
        limit: 1,
        interrupted: 1,
        your_interrupted: 0,
    };
    assert_eq!(summary.waits, Some(RunWait::Slot));
    assert_eq!(summary.slots, Some(expected_slots));

    let history = fixture
        .registry
        .command_run_history(&Origin::User, fixture.command, None, 10)
        .unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].waits, Some(RunWait::Slot));
    assert_eq!(history[0].slots, Some(expected_slots));
    assert!(matches!(
        fixture.registry.replay_command_run(&Origin::User, &request),
        Ok(Some(RunOutcome::Replayed(run)))
            if run.waits == Some(RunWait::Slot) && run.slots == Some(expected_slots)
    ));

    assert_eq!(
        fixture.registry.slot_occupancy(&Origin::User).unwrap(),
        expected_slots
    );
    assert_eq!(
        fixture.registry.slot_occupancy(&other).unwrap(),
        SlotOccupancy {
            running: 1,
            limit: 1,
            interrupted: 1,
            your_interrupted: 1,
        }
    );

    // Once its slot is free it no longer waits, wherever it is read.
    fixture
        .registry
        .use_concurrency(crate::agent_execution::concurrency::Setting::fixed(2));
    assert!(fixture.registry.take_agent_slot(summary.id, 11).unwrap());
    let run = fixture
        .registry
        .command_run(&Origin::User, summary.id)
        .unwrap();
    assert_eq!((run.summary.waits, run.summary.slots), (None, None));
}

#[test]
fn a_run_without_a_usable_record_is_told_from_a_store_that_cannot_answer() {
    let mut fixture = Fixture::new();
    let request = fixture.request();
    let run = fixture
        .submit(&Origin::User, &request, 10)
        .unwrap()
        .accepted
        .unwrap()
        .run
        .id;
    assert!(matches!(
        fixture.registry.command_run(&Origin::User, RunId::new()),
        Err(RunError::RunUnreadable(_))
    ));

    fixture
        .registry
        .db
        .execute(
            "UPDATE command_runs SET record = '{}' WHERE run = ?1",
            [run.to_string()],
        )
        .unwrap();
    assert!(matches!(
        fixture.registry.command_run(&Origin::User, run),
        Err(RunError::RunUnreadable(_))
    ));

    fixture
        .registry
        .db
        .execute_batch("ALTER TABLE command_runs RENAME TO command_runs_away")
        .unwrap();
    assert!(matches!(
        fixture.registry.command_run(&Origin::User, run),
        Err(RunError::Unavailable(_))
    ));
}

#[test]
fn command_run_reports_waiting_for_busy_agent_and_clears_when_running() {
    let mut fixture = Fixture::new();
    let fresh_request = fixture.request();
    let fresh = fixture.submit(&Origin::User, &fresh_request, 5).unwrap();
    let (RunOutcome::Started(fresh_summary) | RunOutcome::ContinuedInBackground(fresh_summary)) =
        fresh.outcome
    else {
        panic!("expected started outcome");
    };
    assert_eq!(fresh_summary.waits, None);
    assert_eq!(fresh_summary.slots, None);

    let first = fixture
        .registry
        .submit_agent(
            &Origin::User,
            &execution(&fixture.project, None, Uuid::new_v4()),
            6,
        )
        .unwrap();
    let first_started = fixture
        .registry
        .update_agent_run(
            first.run.id,
            first.run.revision,
            Update::Started {
                provider_key: "turn-1".into(),
            },
            7,
        )
        .unwrap();
    let mut queued_request = fixture.request();
    queued_request.agent = Some(first.agent.id);
    queued_request.input = Some("follow up".into());
    let queued = fixture.submit(&Origin::User, &queued_request, 10).unwrap();
    let (RunOutcome::Started(queued_summary) | RunOutcome::ContinuedInBackground(queued_summary)) =
        queued.outcome
    else {
        panic!("expected started outcome");
    };
    assert_eq!(queued_summary.waits, Some(RunWait::Agent));
    assert_eq!(queued_summary.slots, None);

    let history = fixture
        .registry
        .command_run_history(&Origin::User, fixture.command, None, 10)
        .unwrap();
    assert_eq!(history[0].id, queued_summary.id);
    assert_eq!(history[0].waits, Some(RunWait::Agent));

    // Once the earlier run finishes and the queued command run starts running,
    // history no longer marks it as waiting.
    fixture
        .registry
        .update_agent_run(
            first.run.id,
            first_started.revision,
            Update::Finished {
                state: State::Succeeded,
                result: Default::default(),
            },
            11,
        )
        .unwrap();
    let queued_run = fixture.registry.agent_run(queued_summary.id).unwrap();
    fixture
        .registry
        .update_agent_run(
            queued_run.id,
            queued_run.revision,
            Update::Started {
                provider_key: "turn-2".into(),
            },
            12,
        )
        .unwrap();
    let history = fixture
        .registry
        .command_run_history(&Origin::User, fixture.command, None, 10)
        .unwrap();
    assert_eq!(history[0].state, State::Running);
    assert_eq!(history[0].waits, None);
}

/// Its account and what is said of that change together. What a later release
/// saved with it stays, and a run no command started is left alone.
#[test]
fn a_run_that_moved_is_recorded_with_its_new_account() {
    let mut fixture = Fixture::new();
    let request = fixture.request();
    let accepted = fixture.submit(&Origin::User, &request, 1).unwrap();
    let run = accepted.accepted.unwrap().run.id;
    fixture
        .registry
        .db
        .execute(
            "UPDATE command_runs SET record = json_set(record, '$.later', 'kept')",
            [],
        )
        .unwrap();
    let other: AccountId = format!("claude/{}", Uuid::from_u128(1)).parse().unwrap();
    let mut goes_on = |reason, unlisted| {
        let to = NewAccount {
            account: &other,
            reason,
            unlisted,
        };
        fixture.registry.command_run_went_on(run, &to).unwrap();
        let summary = fixture
            .registry
            .command_run(&Origin::User, run)
            .unwrap()
            .summary;
        let routing = summary.routing.unwrap();
        assert_eq!(routing.account, other);
        (routing.reason, summary.unlisted)
    };
    assert_eq!(
        goes_on(None, None),
        (RoutingReason::SelectedAccount, None),
        "the note was about the account it left"
    );
    let note = "It doesn't list the effort.";
    assert_eq!(
        goes_on(Some((RoutingReason::UserOverride, None)), Some(note)),
        (RoutingReason::UserOverride, Some(note.to_owned()))
    );
    let later: String = fixture
        .registry
        .db
        .query_row(
            "SELECT json_extract(record, '$.later') FROM command_runs",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(later, "kept");
    let to = NewAccount {
        account: &other,
        reason: None,
        unlisted: None,
    };
    fixture
        .registry
        .command_run_went_on(RunId::new(), &to)
        .unwrap();
}
