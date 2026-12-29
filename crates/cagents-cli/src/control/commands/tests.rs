use super::*;
use crate::control::tests::definition_in_help;
use cagents::{
    agent::Provider,
    agent_execution::{self, Origin, State},
    commands::{Command, CommandRun, CreatedBy, RunSummary, Session, Variant},
    model::{AgentId, RunId},
};

struct Stub<F>(F);

impl<F> Transport for Stub<F>
where
    F: FnMut(Request, Option<Instant>) -> Result<Response, AppError>,
{
    fn send(&mut self, request: Request, deadline: Option<Instant>) -> Result<Response, AppError> {
        (self.0)(request, deadline)
    }

    fn read_wait_mail(&mut self, _deadline: Instant) -> Result<Vec<Message>, AppError> {
        Ok(Vec::new())
    }

    fn automations_running(&mut self, _command: Uuid) -> Option<Vec<String>> {
        Some(vec!["Nightly".into()])
    }
}

fn execute_with(
    command: CommandCommand,
    project_path: impl FnOnce(Option<PathBuf>) -> Result<PathBuf, AppError>,
    send: impl FnMut(Request, Option<Instant>) -> Result<Response, AppError>,
) -> Result<CommandOutput, AppError> {
    super::execute_with(command, project_path, &mut Stub(send))
}

fn arguments(args: &[&str]) -> CommandCommand {
    match Cli::try_parse_from(
        ["cagents", "command"]
            .into_iter()
            .chain(args.iter().copied()),
    )
    .unwrap()
    .command
    {
        TopCommand::Command { command } => command,
        other => panic!("unexpected command: {other:?}"),
    }
}

#[test]
fn run_options_validate_subject_and_keep_global_json() {
    let id = Uuid::from_u128(1).to_string();
    assert!(
        Cli::try_parse_from([
            "cagents", "command", "run", &id, "--pr", "2", "--issue", "3"
        ])
        .is_err()
    );
    let parsed = Cli::try_parse_from([
        "cagents", "command", "run", &id, "--issue", "3", "--wait", "--json",
    ])
    .unwrap();
    assert!(parsed.global.json);
    assert!(
        matches!(parsed.command, TopCommand::Command { command: CommandCommand::Run { issue: Some(issue), wait, .. } } if issue == "3" && wait.wait)
    );
    assert!(
        Cli::try_parse_from(["cagents", "command", "history", &id, "--before-ms", "1"]).is_err()
    );
}

fn saved(id: Uuid) -> Command {
    Command {
        id,
        revision: 4,
        definition: Definition {
            name: "Review summary".into(),
            description: "Summarize a pull request".into(),
            accepts: Accepts::PullRequest,
            prompt: "Summarize {{pr.url}}".into(),
            input_label: None,
            variants: vec![Variant {
                provider: Provider::Codex,
                model: None,
                reasoning_effort: None,
                permission_mode: None,
            }],
            accounts: Default::default(),
            session: Session::Foreground,
        },
        created_by: CreatedBy::User,
    }
}

fn accepted(id: Uuid, state: State) -> Run {
    let run = RunId::new();
    let agent = AgentId::new();
    Run {
        summary: RunSummary {
            id: run,
            agent,
            provenance: CommandRun {
                command: id,
                revision: 4,
                hook: None,
                cause_chain: Default::default(),
            },
            origin: Origin::User,
            subject: None,
            input: None,
            project: "/work".into(),
            session: Session::Background,
            routing: None,
            accepted_ms: 123,
            state,
            waits: None,
            slots: None,
            unlisted: None,
        },
        execution: agent_execution::Run {
            id: run,
            agent,
            state,
            revision: 1,
            accepted_ms: 123,
            started_ms: Some(124),
            finished_ms: state.is_terminal().then_some(125),
            provider_key: None,
            result: agent_execution::ResultSummary::default(),
        },
    }
}

#[test]
fn url_run_reads_current_revision_and_waits_for_exact_already_running_receipt() {
    let id = Uuid::from_u128(1);
    let key = Uuid::from_u128(2);
    let run = accepted(id, State::Succeeded);
    let mut sent = Vec::new();
    let args = arguments(&[
        "run",
        "Review summary",
        "--pr",
        "https://github.com/example/project/pull/16",
        "--account",
        "codex/system",
        "--input",
        "focus on releases",
        "--wait",
        "--idempotency-key",
        &key.to_string(),
    ]);
    let output = execute_with(
        args,
        |_| panic!("a full URL does not use the CLI working directory"),
        |request, deadline| {
            let response = match &request {
                Request::Find { name } => {
                    assert_eq!(name, "Review summary");
                    assert_eq!(deadline, None);
                    Response::Command(Box::new(saved(id)))
                }
                Request::Run(request) => {
                    assert_eq!(request.command, id);
                    assert_eq!(request.revision, 4);
                    assert_eq!(request.idempotency_key, key);
                    assert_eq!(request.input.as_deref(), Some("focus on releases"));
                    assert_eq!(request.project, None);
                    assert_eq!(request.agent, None);
                    assert_eq!(request.account.as_ref().unwrap().as_str(), "codex/system");
                    let subject = request.subject.as_ref().unwrap();
                    assert_eq!(subject.number, 16);
                    assert_eq!(subject.kind, SubjectKind::PullRequest);
                    assert_eq!(subject.repository.as_ref().unwrap().name, "project");
                    Response::Run(Box::new(RunOutcome::AlreadyRunning(run.summary.clone())))
                }
                Request::ShowRun { id } => {
                    assert_eq!(*id, run.summary.id);
                    assert!(deadline.is_some_and(|deadline| deadline > Instant::now()));
                    Response::RunStatus(Box::new(run.clone()))
                }
                other => panic!("unexpected request: {other:?}"),
            };
            sent.push(request);
            Ok(response)
        },
    )
    .unwrap();
    assert!(matches!(
        sent.as_slice(),
        [
            Request::Find { .. },
            Request::Run(_),
            Request::ShowRun { .. }
        ]
    ));
    assert_eq!(output.data["disposition"], "already_running");
    assert!(output.human.contains("\nProject /work"), "{}", output.human);
    assert_eq!(output.data["idempotency_key"], json!(key));
    assert_eq!(output.data["run"]["id"], json!(run.summary.id));
    assert_eq!(output.data["outcome"], "succeeded");
}

#[test]
fn a_run_a_link_took_to_another_project_names_both() {
    use cagents::workspace_model::{CheckoutFixture, fixture_git};
    let checkout = |remotes: &[(&str, &str)]| {
        let checkout = CheckoutFixture::new();
        for (name, url) in remotes {
            fixture_git(&checkout.main, &["remote", "add", name, url]);
        }
        checkout
    };
    let parent = checkout(&[("origin", "https://github.com/example/project")]);
    let other = checkout(&[("origin", "https://github.com/example/unrelated")]);
    // A fork that names its parent in a remote, and one only `gh` was told of.
    let fork = checkout(&[
        ("origin", "https://github.com/someone/project"),
        ("upstream", "git@github.com:Example/project.git"),
    ]);
    let told = checkout(&[("origin", "https://github.com/someone/project")]);
    fixture_git(
        &told.main,
        &["config", "remote.origin.gh-resolved", "example/project"],
    );
    let id = Uuid::from_u128(1);
    let run = |project: Option<&Path>, used: &Path| {
        let id = id.to_string();
        let mut args = vec![
            "run",
            &id,
            "--revision",
            "4",
            "--pr",
            "https://github.com/example/project/pull/16",
        ];
        args.extend(
            project
                .iter()
                .flat_map(|path| ["--project", path.to_str().unwrap()]),
        );
        let mut accepted = accepted(Uuid::from_u128(1), State::Accepted).summary;
        accepted.project = used.to_path_buf();
        execute_with(
            arguments(&args),
            |path| Ok(path.expect("only a named project is asked for")),
            |request, _| {
                let Request::Run(request) = request else {
                    panic!("a pinned revision does not need a lookup");
                };
                assert_eq!(request.project.as_deref(), project);
                Ok(Response::Run(Box::new(RunOutcome::Started(
                    accepted.clone(),
                ))))
            },
        )
        .unwrap()
    };

    // Named by its linked worktree, a project is still called by its own path.
    for named in [&other.main, &other.linked] {
        let output = run(Some(named), &parent.repository);
        let (used, meant) = (
            format::project_location(&parent.repository),
            format::project_location(&other.repository),
        );
        assert!(
            output.human.ends_with(&format!(
                "\nThe link belongs to {used}, not to {meant}, which --project named, so the run is in {used}."
            )),
            "{}",
            output.human
        );
        assert_eq!(output.data["disposition"], "started");
        assert_eq!(
            output.data["project_from_link"],
            json!({"named": other.repository, "used": parent.repository})
        );
    }

    // Nothing is said of the project that was named, of a fork and its parent
    // either way around, or when none was named.
    for (named, used) in [
        (Some(parent.linked.as_path()), &parent),
        (Some(fork.main.as_path()), &parent),
        (Some(told.main.as_path()), &parent),
        (Some(parent.main.as_path()), &told),
        (None, &parent),
    ] {
        let output = run(named, &used.repository);
        assert!(!output.human.contains("--project"), "{}", output.human);
        assert!(output.data.get("project_from_link").is_none());
    }
}

#[test]
fn numeric_run_carries_working_project_and_keeps_key_on_a_transport_failure() {
    let id = Uuid::from_u128(1);
    let args = arguments(&["run", &id.to_string(), "--issue", "8", "--revision", "4"]);
    let mut key = None;
    let Err(error) = execute_with(
        args,
        |given| {
            assert_eq!(given, None);
            Ok("/work tree".into())
        },
        |request, _| {
            let Request::Run(request) = request else {
                panic!("a pinned revision does not need a lookup");
            };
            assert_eq!(request.project.as_deref(), Some(Path::new("/work tree")));
            assert_eq!(
                request.subject,
                Some(Subject {
                    kind: SubjectKind::Issue,
                    repository: None,
                    number: 8,
                })
            );
            key = Some(request.idempotency_key);
            Err(AppError::new("connection", "Connection closed"))
        },
    ) else {
        panic!("a lost response must report the retry key");
    };
    let key = key.unwrap();
    assert!(error.message.contains(&format!(
        "--revision 4 --idempotency-key {key} --project '/work tree'"
    )));
    let details = error.details.unwrap();
    assert_eq!(details["command"], json!(id));
    assert_eq!(details["idempotency_key"], json!(key));
    assert_eq!(details["project"], json!("/work tree"));
}

#[test]
fn proposal_resolution_carries_the_exact_reviewed_revision() {
    let id = Uuid::from_u128(1);
    for (verb, approved) in [("approve", true), ("reject", false)] {
        let args = arguments(&[verb, &id.to_string(), "--revision", "2"]);
        let Err(error) = execute_with(
            args,
            |_| unreachable!(),
            |request, deadline| {
                assert_eq!(deadline, None);
                assert_eq!(
                    request,
                    Request::ResolveProposal {
                        id,
                        revision: 2,
                        approved,
                    }
                );
                Ok(Response::Refused(RunError::CommandChanged {
                    current_revision: 3,
                }))
            },
        ) else {
            panic!("an outdated proposal must fail");
        };
        assert_eq!(error.kind, "command_changed");
        assert_eq!(
            error.details.unwrap()["CommandChanged"]["current_revision"],
            3
        );
    }
}

#[test]
fn an_ambiguous_repository_prints_every_candidate_and_structured_details() {
    let repository =
        cagents::github_identity::GitHubRepoKey::new("github.com", None, "owner", "project")
            .unwrap();
    let projects = vec![PathBuf::from("/first/.git"), PathBuf::from("/second")];
    let error = refusal(
        RunError::AmbiguousRepository {
            repository,
            projects: projects.clone(),
        },
        None,
    );
    assert_eq!(error.kind, "ambiguous_repository");
    assert!(error.message.contains("--project:\n  /first\n  /second"));
    assert_eq!(
        error.details.unwrap()["AmbiguousRepository"]["projects"],
        json!(projects)
    );
}

#[test]
fn create_and_edit_forward_the_same_file_and_preserve_retry_identity() {
    let id = Uuid::from_u128(1);
    let key = Uuid::from_u128(2);
    let command = saved(id);
    let file = tempfile::NamedTempFile::new().unwrap();
    serde_json::to_writer(&file, &command.definition).unwrap();
    let definition = file.path().to_str().unwrap();
    let id_argument = id.to_string();

    for (mut args, expected) in [
        (
            vec!["create", "--definition", definition],
            Request::Create {
                request: key,
                definition: command.definition.clone(),
            },
        ),
        (
            vec![
                "edit",
                &id_argument,
                "--revision",
                "3",
                "--definition",
                definition,
            ],
            Request::Edit {
                request: key,
                id,
                revision: 3,
                definition: command.definition.clone(),
            },
        ),
    ] {
        let key_argument = key.to_string();
        args.extend(["--request-id", &key_argument]);
        let output = execute_with(
            arguments(&args),
            |_| unreachable!(),
            |request, deadline| {
                assert_eq!(request, expected);
                assert_eq!(deadline, None);
                Ok(Response::Command(Box::new(command.clone())))
            },
        )
        .unwrap();
        assert_eq!(output.data["command"]["revision"], 4);
    }
}

#[test]
fn edit_by_name_retries_by_the_resolved_command_id() {
    let id = Uuid::from_u128(1);
    let key = Uuid::from_u128(2);
    let command = saved(id);
    let file = tempfile::NamedTempFile::new().unwrap();
    serde_json::to_writer(&file, &command.definition).unwrap();

    let Err(error) = execute_with(
        arguments(&[
            "edit",
            &command.definition.name,
            "--revision",
            "4",
            "--definition",
            file.path().to_str().unwrap(),
            "--request-id",
            &key.to_string(),
        ]),
        |_| unreachable!(),
        |request, _| match request {
            Request::Find { name } => {
                assert_eq!(name, command.definition.name);
                Ok(Response::Command(Box::new(command.clone())))
            }
            Request::Edit {
                request,
                id: edited,
                ..
            } => {
                assert_eq!((request, edited), (key, id));
                Err(AppError::new("timeout", "Connection timed out"))
            }
            other => panic!("Unexpected request {other:?}"),
        },
    ) else {
        panic!("a lost edit response must include a retry hint");
    };

    assert!(error.message.contains(&format!(
        "command edit {id} --revision 4 --request-id {key}"
    )));
    let details = error.details.unwrap();
    assert_eq!(details["command"], json!(id));
    assert_eq!(details["request_id"], json!(key));
}

#[test]
fn an_existing_agent_needs_no_cli_project() {
    let id = Uuid::from_u128(1);
    let agent = AgentId::new();
    let mut run = accepted(id, State::Accepted).summary;
    run.agent = agent;
    let args = arguments(&[
        "run",
        &id.to_string(),
        "--revision",
        "4",
        "--agent",
        &agent.to_string(),
    ]);
    let output = execute_with(
        args,
        |_| panic!("an existing agent supplies the project"),
        |request, _| {
            let Request::Run(request) = request else {
                panic!("unexpected request");
            };
            assert_eq!(request.project, None);
            assert_eq!(request.agent, Some(agent));
            Ok(Response::Run(Box::new(RunOutcome::ContinuedInBackground(
                run.clone(),
            ))))
        },
    )
    .unwrap();
    assert_eq!(output.data["disposition"], "continued_in_background");
    assert_eq!(output.data["run"]["agent"], json!(agent));
}

#[test]
fn a_hosted_command_wait_returns_the_childs_message_and_acknowledges_it() {
    use cagents::{
        agent_execution::{Operation, Reply, mailbox},
        model::{BootId, HostIncarnation, HostSessionId, MessageId},
    };
    let command = Uuid::from_u128(1);
    let key = Uuid::from_u128(2);
    let run = accepted(command, State::Running);
    let run_id = run.summary.id;
    let message = Message {
        id: MessageId::new(),
        from: mailbox::Party::user(),
        to: mailbox::Party::user(),
        reply_to: None,
        body: "Which migration should I use?".into(),
        wait_until_ms: None,
        state: mailbox::State::Pending,
        created_ms: 20,
    };
    let authority = Authority::session("synthetic-command-wait-authority".into());
    let exchange = [
        (
            ClientRequest::Command {
                authority: authority.clone(),
                operation: Request::Run(RunRequest {
                    command,
                    revision: 4,
                    subject: None,
                    input: None,
                    project: Some("/work".into()),
                    agent: None,
                    idempotency_key: key,
                    account: None,
                }),
            },
            ServerResponse::Command(Response::Run(Box::new(RunOutcome::Started(
                run.summary.clone(),
            )))),
        ),
        (
            ClientRequest::Command {
                authority: authority.clone(),
                operation: Request::ShowRun { id: run_id },
            },
            ServerResponse::Command(Response::RunStatus(Box::new(run))),
        ),
        (
            ClientRequest::Agent {
                authority: authority.clone(),
                operation: Operation::PeekInbox(mailbox::Inbox {
                    all: false,
                    replies_to: None,
                }),
            },
            ServerResponse::Agent(Reply::Inbox(vec![message.clone()])),
        ),
        (
            ClientRequest::Agent {
                authority: authority.clone(),
                operation: Operation::AcknowledgeInbox(mailbox::Receipt {
                    ids: vec![message.id],
                }),
            },
            ServerResponse::Agent(Reply::InboxAcknowledged),
        ),
    ];
    let (stream, mut peer) = UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    peer.set_write_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let server = thread::spawn(move || {
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("command-wait"),
            boot_id: BootId::new("command-wait"),
            host_incarnation: HostIncarnation::new("command-wait"),
        };
        let answer = |peer: &mut UnixStream, request: ClientEnvelope, response| {
            write_frame(
                peer,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request.request_id),
                    proof: proof.clone(),
                    message: ServerMessage::Response { response },
                },
            )
            .unwrap();
        };
        let first: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
        assert!(matches!(first.request, ClientRequest::Connect { .. }));
        answer(
            &mut peer,
            first,
            ServerResponse::Connected {
                proof: proof.clone(),
                resumed: vec![],
            },
        );
        for (expected, response) in exchange {
            let request: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
            assert_eq!(request.proof.as_ref(), Some(&proof));
            assert_eq!(request.request, expected);
            answer(&mut peer, request, response);
        }
    });
    let context = ServiceRequestContext {
        authority,
        person_in_shell: Some(false),
    };
    let mut client = Connection {
        client: Some(ControlClient::from_stream(stream).unwrap()),
        context: &context,
    };
    let output = super::execute_with(
        arguments(&[
            "run",
            &command.to_string(),
            "--wait",
            "--revision",
            "4",
            "--idempotency-key",
            &key.to_string(),
        ]),
        |_| Ok("/work".into()),
        &mut client,
    )
    .unwrap();
    server.join().unwrap();

    assert_eq!(output.data["ended_by"], "messages");
    assert_eq!(output.data["outcome"], "waiting");
    assert_eq!(output.exit_code(), ExitCode::from(5));
    assert_eq!(output.data["run"]["id"], json!(run_id));
    assert_eq!(output.data["messages"][0]["id"], json!(message.id));
    assert_eq!(output.data["messages"][0]["state"], "Read");
    assert!(output.human.contains(&message.body));
    assert!(output.human.contains(" reply "));
}

#[test]
fn an_unknown_name_reports_the_name_without_a_placeholder_id() {
    let Err(error) = execute_with(
        arguments(&["show", "Deleted command"]),
        |_| unreachable!(),
        |request, _| {
            assert_eq!(
                request,
                Request::Find {
                    name: "Deleted command".into(),
                }
            );
            Ok(Response::Refused(RunError::CommandUnavailable {
                command: Uuid::nil(),
            }))
        },
    ) else {
        panic!("an unknown command should fail");
    };
    assert_eq!(error.kind, "command_unavailable");
    assert!(error.message.contains("Deleted command"));
    assert_eq!(error.details, Some(json!({"name": "Deleted command"})));
}

#[test]
fn by_uuid_history_does_not_require_the_command_to_still_exist() {
    let id = Uuid::from_u128(1);
    let mut read = false;
    execute_with(
        arguments(&["history", &id.to_string()]),
        |_| unreachable!(),
        |request, _| {
            assert!(!read, "only the history request is needed");
            read = true;
            assert_eq!(
                request,
                Request::History {
                    command: id,
                    before: None,
                    limit: super::super::budget::DEFAULT_ROWS as u32,
                },
            );
            Ok(Response::History(vec![]))
        },
    )
    .unwrap();
    assert!(read);
}

#[test]
fn awaiting_confirmation_ends_wait_without_querying_the_unstarted_run() {
    let id = Uuid::from_u128(1);
    let run = accepted(id, State::Accepted).summary;
    let output = execute_with(
        arguments(&["run", &id.to_string(), "--revision", "4", "--wait"]),
        |_| Ok("/work".into()),
        |request, _| {
            assert!(matches!(request, Request::Run(_)), "{request:?}");
            Ok(Response::Run(Box::new(RunOutcome::AwaitingConfirmation(
                run.clone(),
            ))))
        },
    )
    .unwrap();
    assert_eq!(output.data["disposition"], "awaiting_confirmation");
    assert_eq!(output.data["ended_by"], "confirmation");
    assert_eq!(output.exit_code(), ExitCode::from(5));
    assert!(output.human.contains("Confirm the run in cagents"));
}

#[test]
fn no_eligible_account_prints_the_first_reset_and_retains_the_account_identity() {
    use cagents::commands::AccountReset;

    let reset = AccountReset {
        provider: Provider::Codex,
        account: "codex/system".parse().unwrap(),
        reset_ms: super::super::sessions::now_ms() + 3_600_000,
    };
    let expected = json!(reset);
    let unnamed = refusal(
        RunError::NoEligibleAccount {
            earliest: Some(reset.clone()),
        },
        None,
    );
    assert!(unnamed.message.contains("(codex/system)"));
    let error = refusal(
        RunError::NoEligibleAccount {
            earliest: Some(reset),
        },
        Some("codex me@example.invalid (own login)".into()),
    );
    assert_eq!(error.kind, "no_eligible_account");
    assert!(error.message.contains("earliest Codex account"));
    assert!(
        error
            .message
            .contains("(codex me@example.invalid (own login))"),
        "{}",
        error.message
    );
    assert_eq!(
        error.details.unwrap()["NoEligibleAccount"]["earliest"],
        expected
    );
}

#[test]
fn proposal_review_shows_requested_and_capped_permission_settings() {
    use cagents::{agent_execution::Lineage, commands::Proposal, model::TerminalId};

    let owner = Lineage(TerminalId::new());
    let mut requested = saved(Uuid::from_u128(1)).definition;
    requested.input_label = Some("Focus".into());
    requested.variants[0].permission_mode = Some("never/danger-full-access".into());
    let mut definition = requested.clone();
    definition.variants[0].permission_mode = Some("on-request/workspace-write".into());
    let proposal = Proposal {
        id: Uuid::from_u128(2),
        revision: 1,
        owner,
        change: Change::Create,
        definition,
        state: ProposalState::Pending,
        requested,
        created_ms: 123,
    };
    let (data, human) = render(Response::Proposal(Box::new(proposal)), None).unwrap();
    assert!(human.contains("Requested definition"));
    assert!(human.contains("Definition with permission limits"));
    assert!(human.contains("never/danger-full-access"));
    assert!(human.contains("on-request/workspace-write"));
    assert_eq!(data["proposal"]["requested"]["input_label"], "Focus");
    assert_eq!(data["proposal"]["created_ms"], 123);
}

/// Reading or approving an agent's change to a command names the automations
/// that go on to follow it with nobody there.
#[test]
fn a_changed_command_names_the_automations_that_follow_it() {
    use cagents::{agent_execution::Lineage, commands::Proposal, model::TerminalId};

    let command = Uuid::from_u128(1);
    let id = Uuid::from_u128(2).to_string();
    let approved = ProposalState::Approved {
        target: command,
        revision: 5,
    };
    let edit = Change::Edit {
        command,
        revision: 4,
    };
    for (words, change, state, names) in [
        (
            vec!["proposals", id.as_str()],
            edit,
            ProposalState::Pending,
            true,
        ),
        (
            vec!["approve", id.as_str(), "--revision", "1"],
            edit,
            approved,
            true,
        ),
        (
            vec!["proposals", id.as_str()],
            Change::Create,
            ProposalState::Pending,
            false,
        ),
    ] {
        let definition = saved(command).definition;
        let output = execute_with(
            arguments(&words),
            |_| unreachable!(),
            |_, _| {
                Ok(Response::Proposal(Box::new(Proposal {
                    id: Uuid::from_u128(2),
                    revision: 1,
                    owner: Lineage(TerminalId::new()),
                    change,
                    definition: definition.clone(),
                    state,
                    requested: definition.clone(),
                    created_ms: 123,
                })))
            },
        )
        .unwrap();
        assert_eq!(output.human.contains("“Nightly”"), names, "{words:?}");
        assert_eq!(output.data.get("automations").is_some(), names);
    }
}

/// #7395: a full page of runs ends with the whole command for the next, and
/// each run keeps to one line however long its input or deep its project.
#[test]
fn a_full_page_of_runs_names_the_command_for_the_next() {
    let id = Uuid::from_u128(1);
    let runs: Vec<RunSummary> = (0..2)
        .map(|_| RunSummary {
            input: Some("Check the nightly job\nand fix what fails. ".repeat(100)),
            project: format!("/srv/{}checkout", "deeply/nested/".repeat(12)).into(),
            ..accepted(id, State::Succeeded).summary
        })
        .collect();
    let last = runs[1].id;
    let output = execute_with(
        arguments(&["history", &id.to_string(), "--limit", "2"]),
        |_| unreachable!(),
        |request, _| {
            assert!(
                matches!(request, Request::History { limit: 2, .. }),
                "{request:?}"
            );
            Ok(Response::History(runs.clone()))
        },
    )
    .unwrap();
    let human = &output.human;
    assert!(
        human.ends_with(&format!(
            "\nhint: `{} command history {id} --limit 2 --before-ms 123 --before-run {last}` \
             lists earlier runs",
            format::program()
        )),
        "{human}"
    );
    let (table, _) = human.rsplit_once("\nhint: ").unwrap();
    assert_eq!(table.lines().count(), 3, "{human}");
    let max_width = super::super::budget::line_width().max(super::super::budget::LINE_WIDTH);
    assert!(
        table
            .lines()
            .all(|line| unicode_width::UnicodeWidthStr::width(line) <= max_width),
        "{human}"
    );
    assert!(table.contains("/nested/checkout  "), "{human}");
    assert_eq!(output.data["next"]["run"], json!(last));
}

#[test]
fn a_misspelled_definition_field_is_refused_where_it_was_written() {
    let mut definition = serde_json::to_value(saved(Uuid::from_u128(1)).definition).unwrap();
    definition["accounts"] = json!({"pinned": ["codex/system"]});
    definition["variants"][0]["provider"] = json!("codex");
    let read = |definition: &Value| {
        let file = tempfile::NamedTempFile::new().unwrap();
        serde_json::to_writer(&file, definition).unwrap();
        definition_from(file.path(), |_| {}).map_err(|error| {
            // The refusal names the file first.
            error
                .message
                .strip_prefix(&format!("{}: ", file.path().display()))
                .expect("the file's name")
                .to_owned()
        })
    };
    let Ok(accepted) = read(&definition) else {
        panic!("a complete definition is accepted");
    };
    assert_eq!(accepted.variants[0].provider, Provider::Codex);

    let mut variant = definition.clone();
    variant["variants"][0]["permission-mode"] = json!("read-only");
    let Err(error) = read(&variant) else {
        panic!("a misspelled permission mode must not run in the default one");
    };
    assert_eq!(
        error,
        "Unknown field \"permission-mode\" in variants, entry 1. \
         It takes model, permission_mode, provider, reasoning_effort"
    );
    definition["promt"] = json!("x");
    let Err(error) = read(&definition) else {
        panic!("an unknown field must be refused");
    };
    assert!(
        error.starts_with("Unknown field \"promt\". It takes "),
        "{error}"
    );
}

#[test]
fn a_new_command_may_leave_out_what_it_accepts_and_an_edit_may_not() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let definition = json!({
        "name": "tidy",
        "prompt": "Tidy up",
        "variants": [{"provider": "claude"}],
    });
    serde_json::to_writer(&file, &definition).unwrap();
    let path = file.path().to_str().unwrap();
    let mut sent = None;
    let _ = execute_with(
        arguments(&["create", "--definition", path]),
        |_| panic!("saving needs no project"),
        |request, _| {
            sent = Some(request);
            Err(AppError::new("protocol", "stop here"))
        },
    );
    let Some(Request::Create { definition, .. }) = sent else {
        panic!("the definition is complete enough to send");
    };
    assert_eq!(definition.accepts, Accepts::Nothing);

    let id = Uuid::from_u128(1).to_string();
    let Err(error) = execute_with(
        arguments(&["edit", &id, "--revision", "1", "--definition", path]),
        |_| panic!("saving needs no project"),
        |request, _| panic!("an incomplete edit was sent: {request:?}"),
    ) else {
        panic!("an edit that leaves out a field must be refused");
    };
    assert!(
        error.message.contains("missing field `accepts`"),
        "{}",
        error.message
    );
    assert!(
        error
            .message
            .ends_with("command create --help` shows a definition"),
        "{}",
        error.message
    );
}

#[test]
fn the_command_definition_in_the_help_is_accepted() {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), definition_in_help(&["command", "create"])).unwrap();
    let Ok(definition) = definition_from(file.path(), |_| {}) else {
        panic!("the example is a definition");
    };
    definition.validate_template().unwrap();
}

#[test]
fn listings_name_their_enumerations_as_other_listings_do() {
    use cagents::{
        account::routing::UsageGap,
        commands::{
            ProposalSummary, RefusalReason, RefusedCandidate, RoutingDecision, RoutingReason,
            Summary,
        },
    };
    let id = Uuid::from_u128(1);
    let lineage = agent_execution::Lineage(cagents::model::TerminalId::new());
    let by_agent = CreatedBy::Agent {
        lineage,
        name: "Release Notes".into(),
    };
    let listed = |response| render(response, None).ok().unwrap().0;

    let data = listed(Response::Listed(vec![Summary {
        id,
        revision: 4,
        name: "Review Summary".into(),
        description: String::new(),
        accepts: Accepts::PullRequest,
        input_label: None,
        providers: vec![Provider::Claude, Provider::Antigravity],
        created_by: by_agent,
        updated_at: 1,
        last_run_at: None,
    }]));
    let row = &data["commands"][0];
    assert_eq!(row["providers"], json!(["claude", "agy"]));
    assert_eq!(
        row["created_by"],
        json!({"agent": {"lineage": lineage, "name": "Release Notes"}})
    );
    assert_eq!(row["name"], "Review Summary");

    let mut run = accepted(id, State::Succeeded).summary;
    let account = cagents::account::Account::system(Provider::Codex).id();
    run.routing = Some(RoutingDecision {
        provider: Provider::Codex,
        account: account.clone(),
        model: Some("GPT-Example".into()),
        reason: RoutingReason::MissingUsage {
            gap: UsageGap::Stale,
        },
        effort: None,
        variant_index: 0,
        window: None,
        refused: vec![RefusedCandidate {
            provider: Provider::Claude,
            account: None,
            variant_index: 1,
            reason: RefusalReason::LoginNeeded,
        }],
    });
    let data = listed(Response::History(vec![run]));
    let row = &data["runs"][0];
    assert_eq!(row["state"], "succeeded");
    assert_eq!(row["origin"], "user");
    assert_eq!(row["routing"]["provider"], "codex");
    assert_eq!(row["routing"]["account"], json!(account));
    assert_eq!(row["routing"]["model"], "GPT-Example");
    assert_eq!(
        row["routing"]["reason"],
        json!({"missing_usage": {"gap": "stale"}})
    );
    assert_eq!(row["routing"]["refused"][0]["provider"], "claude");
    assert_eq!(row["routing"]["refused"][0]["reason"], "login_needed");

    let data = listed(Response::Proposals(vec![ProposalSummary {
        id,
        revision: 1,
        owner: lineage,
        change: Change::Create,
        name: "Review Summary".into(),
        state: ProposalState::Pending,
    }]));
    assert_eq!(data["proposals"][0]["change"], "create");
    assert_eq!(data["proposals"][0]["state"], "pending");
}

/// A refusal of the daemon that took over doesn't hide that the first may
/// have accepted the run: its key is told, and what refused it.
#[test]
fn a_refusal_after_a_lost_answer_still_tells_the_key() {
    let key = Uuid::new_v4();
    let refused = || {
        Ok(Response::Refused(RunError::PermissionDenied(
            "The session isn't running".into(),
        )))
    };
    let lost = retry_error(
        keyed_answer(refused(), true).unwrap_err(),
        "Retry with this key",
        json!({ "idempotency_key": key }),
    );
    assert_eq!(lost.kind, "connection");
    assert!(lost.message.contains("may have been done"));
    assert!(lost.message.contains("The session isn't running"));
    assert!(lost.message.ends_with("Retry with this key"));
    assert_eq!(lost.details.unwrap()["idempotency_key"], json!(key));

    // Asked once, it is the daemon's own refusal.
    assert!(matches!(
        keyed_answer(refused(), false),
        Ok(Response::Refused(RunError::PermissionDenied(_)))
    ));
}

#[test]
fn wait_for_run_continues_past_transient_mail_timeout_until_deadline() {
    use cagents::{agent_execution::mailbox, model::MessageId};

    struct MailStub<S, M> {
        send: S,
        mail: M,
    }

    impl<S, M> Transport for MailStub<S, M>
    where
        S: FnMut(Request, Option<Instant>) -> Result<Response, AppError>,
        M: FnMut(Instant) -> Result<Vec<Message>, AppError>,
    {
        fn send(
            &mut self,
            request: Request,
            deadline: Option<Instant>,
        ) -> Result<Response, AppError> {
            (self.send)(request, deadline)
        }

        fn read_wait_mail(&mut self, deadline: Instant) -> Result<Vec<Message>, AppError> {
            (self.mail)(deadline)
        }

        fn automations_running(&mut self, _command: Uuid) -> Option<Vec<String>> {
            None
        }
    }

    let command = Uuid::from_u128(1);
    let running = accepted(command, State::Running);
    let run_id = running.summary.id;
    let mut succeeded = running.clone();
    succeeded.summary.state = State::Succeeded;
    succeeded.execution.state = State::Succeeded;
    succeeded.execution.finished_ms = Some(125);

    // A transient timeout on the inbox poll before the overall wait deadline
    // must not cut the wait short; the next poll observes completion.
    let mut show_polls = 0usize;
    let mut mail_polls = 0usize;
    let mut transport = MailStub {
        send: |request, _| {
            assert_eq!(request, Request::ShowRun { id: run_id });
            show_polls += 1;
            let run = if show_polls == 1 {
                running.clone()
            } else {
                succeeded.clone()
            };
            Ok(Response::RunStatus(Box::new(run)))
        },
        mail: |_| {
            mail_polls += 1;
            Err(AppError::new(
                "timeout",
                "the background service did not answer within 5 s",
            ))
        },
    };
    let waited = wait_for_run(
        run_id,
        Instant::now() + Duration::from_secs(30),
        &mut transport,
    )
    .unwrap();
    assert_eq!(show_polls, 2);
    assert_eq!(mail_polls, 1);
    assert_eq!(waited.run.unwrap().execution.state, State::Succeeded);
    assert!(waited.messages.is_empty());

    // A transient mail timeout also keeps mail polling enabled so a later
    // message still wakes the wait.
    let message = Message {
        id: MessageId::new(),
        from: mailbox::Party::user(),
        to: mailbox::Party::user(),
        reply_to: None,
        body: "Need a review".into(),
        wait_until_ms: None,
        state: mailbox::State::Pending,
        created_ms: 20,
    };
    let mut mail_polls = 0usize;
    let mut transport = MailStub {
        send: |request, _| {
            assert_eq!(request, Request::ShowRun { id: run_id });
            Ok(Response::RunStatus(Box::new(running.clone())))
        },
        mail: |_| {
            mail_polls += 1;
            if mail_polls == 1 {
                Err(AppError::new(
                    "timeout",
                    "the background service did not answer within 5 s",
                ))
            } else {
                Ok(vec![message.clone()])
            }
        },
    };
    let waited = wait_for_run(
        run_id,
        Instant::now() + Duration::from_secs(30),
        &mut transport,
    )
    .unwrap();
    assert_eq!(mail_polls, 2);
    assert!(waited.run.is_some());
    assert_eq!(waited.messages.len(), 1);
    assert_eq!(waited.messages[0].id, message.id);

    // Once the overall deadline has actually elapsed, a mail timeout ends
    // the wait as timed out without another poll.
    let mut show_polls = 0usize;
    let mut mail_polls = 0usize;
    let deadline = Instant::now() + Duration::from_millis(250);
    let mut transport = MailStub {
        send: |request, _| {
            assert_eq!(request, Request::ShowRun { id: run_id });
            show_polls += 1;
            Ok(Response::RunStatus(Box::new(running.clone())))
        },
        mail: |limit| {
            mail_polls += 1;
            while Instant::now() < limit {
                let remaining = limit.saturating_duration_since(Instant::now());
                thread::sleep(remaining + Duration::from_millis(5));
            }
            Err(AppError::new("timeout", "deadline elapsed"))
        },
    };
    let waited = wait_for_run(run_id, deadline, &mut transport).unwrap();
    assert_eq!(show_polls, 1);
    assert_eq!(mail_polls, 1);
    assert!(waited.run.is_none());
    assert!(waited.messages.is_empty());
}

#[test]
fn timed_out_mail_poll_retires_the_socket_instead_of_poisoning_show_run() {
    use cagents::{
        agent_execution::{Operation, Reply, mailbox},
        model::{BootId, HostIncarnation, HostSessionId},
    };
    let authority = Authority::session("synthetic-command-wait-timeout-authority".into());
    let server_authority = authority.clone();
    let (stream, mut peer) = UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    peer.set_write_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("command-wait-timeout"),
            boot_id: BootId::new("command-wait-timeout"),
            host_incarnation: HostIncarnation::new("command-wait-timeout"),
        };
        let first: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
        assert!(matches!(first.request, ClientRequest::Connect { .. }));
        write_frame(
            &mut peer,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(first.request_id),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: vec![],
                    },
                },
            },
        )
        .unwrap();
        if let Ok(Some(request)) = read_frame::<ClientEnvelope>(&mut peer) {
            assert_eq!(
                request.request,
                ClientRequest::Agent {
                    authority: server_authority,
                    operation: Operation::PeekInbox(mailbox::Inbox {
                        all: false,
                        replies_to: None,
                    }),
                }
            );
            let _ = release_rx.recv();
            // A delayed reply written after the client timed out must never
            // reach a later ShowRun on the same socket.
            let _ = write_frame(
                &mut peer,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request.request_id),
                    proof,
                    message: ServerMessage::Response {
                        response: ServerResponse::Agent(Reply::Inbox(Vec::new())),
                    },
                },
            );
        }
    });
    let context = ServiceRequestContext {
        authority,
        person_in_shell: Some(false),
    };
    let mut connection = Connection {
        client: Some(ControlClient::from_stream(stream).unwrap()),
        context: &context,
    };
    let error = connection
        .read_wait_mail(Instant::now() + Duration::from_millis(80))
        .unwrap_err();
    assert_eq!(error.kind, "timeout");
    assert!(
        connection.client.is_none(),
        "a timed-out mail poll must retire its socket before the next ShowRun"
    );
    let _ = release_tx.send(());
    server.join().unwrap();
}

#[test]
fn wait_for_run_surfaces_connection_loss_from_mail_poll_at_deadline() {
    struct Stub<S, M> {
        send: S,
        mail: M,
    }

    impl<S, M> Transport for Stub<S, M>
    where
        S: FnMut(Request, Option<Instant>) -> Result<Response, AppError>,
        M: FnMut(Instant) -> Result<Vec<Message>, AppError>,
    {
        fn send(
            &mut self,
            request: Request,
            deadline: Option<Instant>,
        ) -> Result<Response, AppError> {
            (self.send)(request, deadline)
        }

        fn read_wait_mail(&mut self, deadline: Instant) -> Result<Vec<Message>, AppError> {
            (self.mail)(deadline)
        }

        fn automations_running(&mut self, _command: Uuid) -> Option<Vec<String>> {
            None
        }
    }

    let running = accepted(Uuid::from_u128(9), State::Running);
    let run_id = running.summary.id;
    let deadline = Instant::now() + Duration::from_millis(20);
    let mut transport = Stub {
        send: |request, _| {
            assert_eq!(request, Request::ShowRun { id: run_id });
            Ok(Response::RunStatus(Box::new(running.clone())))
        },
        mail: |limit: Instant| {
            let remaining = limit.saturating_duration_since(Instant::now());
            thread::sleep(remaining + Duration::from_millis(5));
            Err(AppError::new(
                "connection",
                "lost connection to the background service before the wait ended",
            ))
        },
    };
    let error = wait_for_run(run_id, deadline, &mut transport)
        .err()
        .expect("connection loss through deadline must not become a timeout");
    assert_eq!(error.kind, "connection");
    assert_eq!(error_exit_code(&error), ExitCode::FAILURE);
}

#[test]
fn command_history_and_run_report_slot_and_agent_waits() {
    use cagents::{agent_execution::concurrency::SlotOccupancy, commands::RunWait};

    let id = Uuid::from_u128(11);
    let mut waiting_slot = accepted(id, State::Accepted).summary;
    waiting_slot.waits = Some(RunWait::Slot);
    waiting_slot.slots = Some(SlotOccupancy {
        running: 4,
        limit: 4,
        interrupted: 3,
        your_interrupted: 0,
    });
    let mut waiting_agent = accepted(id, State::Accepted).summary;
    waiting_agent.waits = Some(RunWait::Agent);
    let starting = accepted(id, State::Accepted).summary;

    assert_eq!(
        command_run_state_label(&waiting_slot),
        "Waiting for an agent slot"
    );
    assert_eq!(command_run_state_label(&waiting_agent), "Waiting for agent");
    assert_eq!(command_run_state_label(&starting), "Queued");

    let output = execute_with(
        arguments(&["history", &id.to_string()]),
        |_| unreachable!(),
        |_, _| {
            Ok(Response::History(vec![
                waiting_slot.clone(),
                waiting_agent.clone(),
            ]))
        },
    )
    .unwrap();
    assert!(
        output.human.contains("Waiting for an agent slot"),
        "{}",
        output.human
    );
    assert!(
        output.human.contains("Waiting for agent"),
        "{}",
        output.human
    );
}

/// Which account takes a run is often only known once it is accepted, so that
/// is where the one who asked for it reads that its effort isn't listed there.
#[test]
fn a_run_says_when_its_account_does_not_list_its_effort() {
    const NOTE: &str = "Codex doesn't list high effort for gpt, so the agent may run at another. It lists: low, medium.";
    let id = Uuid::from_u128(12);
    let started = accepted(id, State::Accepted).summary;
    let run = |unlisted: Option<&str>| {
        let mut summary = started.clone();
        summary.unlisted = unlisted.map(Into::into);
        execute_with(
            arguments(&["run", &id.to_string(), "--revision", "4"]),
            |_| Ok("/work".into()),
            |_, _| {
                Ok(Response::Run(Box::new(RunOutcome::Started(
                    summary.clone(),
                ))))
            },
        )
        .unwrap()
    };
    let noted = run(Some(NOTE));
    assert_eq!(noted.human.matches(NOTE).count(), 1, "{}", noted.human);
    assert_eq!(noted.data["run"]["unlisted"], NOTE);
    let plain = run(None);
    assert_eq!(noted.human, format!("{}\n{NOTE}", plain.human));
    assert!(plain.data["run"].get("unlisted").is_none());
}
