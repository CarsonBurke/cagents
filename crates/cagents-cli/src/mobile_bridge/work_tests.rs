use super::*;
use std::{os::unix::net::UnixStream, path::Path, sync::Arc, thread, time::Duration};

use cagents::{
    agent_execution::{Accepted, Agent, Origin, Run, State},
    model::{BootId, HostIncarnation, HostSessionId, HostSessionProof},
    terminal::ipc::{
        ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode,
        ServerEnvelope, ServerMessage, ServerResponse, capabilities::Capabilities, read_frame,
        write_frame,
    },
    workspace_model::{CheckoutFixture, ModelChannel},
};
use serde_json::json;

fn proof() -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new("session"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    }
}

/// How the fake daemon answers an agent's start.
#[derive(Clone, Copy)]
enum Start {
    Accept,
    Refuse,
    /// Reads the start and closes the connection without answering.
    Lose,
}

/// How the fake daemon answers a new worktree.
#[derive(Clone, Copy)]
enum MakeWorktree {
    /// Makes it with Git, as the daemon does.
    Make,
    /// Makes it, then refuses, as a repeat racing its first request is.
    MakeAndRefuse,
    /// Makes it and closes the connection without answering.
    MakeAndLose,
    /// Closes the connection without making it or answering, as a daemon
    /// that stops does.
    Lose,
}

/// Runs `git` in `directory`, away from the person's configuration.
fn git(directory: &Path, arguments: &[&str]) {
    let status = std::process::Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Cagents")
        .env("GIT_AUTHOR_EMAIL", "cagents@example.invalid")
        .env("GIT_COMMITTER_NAME", "Cagents")
        .env("GIT_COMMITTER_EMAIL", "cagents@example.invalid")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "git {arguments:?}");
}

/// The computer the phone starts work on: one open Git project with a
/// linked worktree, one open folder, and one closed project.
struct Computer {
    checkout: CheckoutFixture,
    folder: tempfile::TempDir,
    model: WorkspaceModel,
    settings: AppSettings,
    installed: serde_json::Value,
    start: Start,
    make_worktree: MakeWorktree,
    /// A channel creation the daemon keeps out of the model, as it does
    /// a deleted channel's ID.
    deleted: Option<ChannelId>,
}

const CLOSED: &str = "/closed/project/.git";

impl Computer {
    fn new() -> Self {
        let checkout = CheckoutFixture::new();
        let folder = tempfile::tempdir().unwrap();
        let project = |repository: &Path, kind, ordinal| ModelProject {
            repository: repository.to_path_buf(),
            name: "project".into(),
            kind,
            ordinal,
        };
        let model = WorkspaceModel {
            projects: vec![
                project(&checkout.repository, ProjectKind::Git, 1),
                project(folder.path(), ProjectKind::Folder, 2),
                project(Path::new(CLOSED), ProjectKind::Git, 3),
            ],
            closed_projects: vec![CLOSED.into()],
            ..WorkspaceModel::default()
        };
        let mut settings = AppSettings::default();
        settings.set_chat_permission_mode(Provider::Claude, "acceptEdits");
        settings.set_chat_model_preference(
            Provider::Claude,
            Some("opus".into()),
            Some("high".into()),
        );
        Self {
            checkout,
            folder,
            model,
            settings,
            installed: json!({"Claude": true, "Codex": true, "Antigravity": false, "Muse": false, "Omp": false}),
            start: Start::Accept,
            make_worktree: MakeWorktree::Make,
            deleted: None,
        }
    }

    fn project_id(&self) -> String {
        self.checkout.repository.to_string_lossy().into_owned()
    }

    fn channel(
        &mut self,
        repository: &Path,
        checkout: Option<PathBuf>,
        internal: bool,
    ) -> ChannelId {
        let id = ChannelId::new();
        self.model.channels.push(ModelChannel {
            id,
            repository: repository.to_path_buf(),
            title: "Channel".into(),
            title_source: ChannelTitleSource::Manual,
            ordinal: self.model.channels.len() as u32 + 1,
            checkout,
            internal,
        });
        id
    }

    /// Sends the phone's `op` with `params` as the bridge would, to a fake
    /// daemon, returning what the phone is told and every request the
    /// daemon got after the handshake.
    fn ask(
        &self,
        op: &str,
        params: serde_json::Value,
    ) -> (Result<Done, api::Error>, Vec<ClientRequest>) {
        let call: api::Call = serde_json::from_value(json!({"op": op, "params": params})).unwrap();
        let request = match Request::of(call).expect("a start-work call") {
            Ok(request) => request,
            Err(error) => return (Err(error), Vec::new()),
        };
        let (bridge_end, daemon_end) = UnixStream::pair().unwrap();
        let daemon = self.daemon(daemon_end);
        let mut control = ControlClient::from_stream(bridge_end).unwrap();
        let done = request.run(&mut control, &self.settings);
        drop(control);
        (done, daemon.join().unwrap())
    }

    fn daemon(&self, stream: UnixStream) -> thread::JoinHandle<Vec<ClientRequest>> {
        let mut model = self.model.clone();
        let installed = self.installed.clone();
        let start = self.start;
        let make_worktree = self.make_worktree;
        let deleted = self.deleted;
        thread::spawn(move || {
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut reader = stream.try_clone().unwrap();
            let mut writer = stream;
            let hello = read_frame::<ClientEnvelope>(&mut reader)
                .unwrap()
                .expect("a handshake");
            let welcome = envelope(
                hello.request_id,
                ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof(),
                        resumed: Vec::new(),
                    },
                },
            );
            write_frame(&mut writer, &Capabilities::supported().with_frame(welcome)).unwrap();
            let mut asked = Vec::new();
            while let Ok(Some(request)) = read_frame::<ClientEnvelope>(&mut reader) {
                asked.push(request.request.clone());
                let message = match request.request {
                    ClientRequest::ReadWorkspaceModel => ServerMessage::Response {
                        response: ServerResponse::WorkspaceModel {
                            model: model.clone(),
                        },
                    },
                    ClientRequest::EditWorkspaceModel {
                        edit:
                            ModelEdit::CreateChannel {
                                id,
                                repository,
                                title,
                                title_source,
                                checkout,
                            },
                    } => {
                        if Some(id) != deleted && model.channel(id).is_none() {
                            model.channels.push(ModelChannel {
                                id,
                                repository,
                                title,
                                title_source,
                                ordinal: 99,
                                checkout,
                                internal: false,
                            });
                        }
                        ServerMessage::Response {
                            response: ServerResponse::WorkspaceModel {
                                model: model.clone(),
                            },
                        }
                    }
                    ClientRequest::DeviceOperation {
                        operation: device_service::Operation::AccountsRead,
                    } => ServerMessage::Response {
                        response: ServerResponse::DeviceOperation {
                            reply: device_service::Reply::Accounts(json!({"installed": installed})),
                        },
                    },
                    ClientRequest::DeviceOperation {
                        operation:
                            device_service::Operation::Git {
                                root,
                                operation:
                                    device_service::GitOperation::CreateWorktree { name, branch },
                            },
                    } => {
                        if let MakeWorktree::Lose = make_worktree {
                            break;
                        }
                        let folder = root.join(".worktrees").join(name);
                        git(
                            &root,
                            &[
                                "worktree",
                                "add",
                                "--quiet",
                                "-b",
                                &branch,
                                &folder.to_string_lossy(),
                            ],
                        );
                        match make_worktree {
                            MakeWorktree::Make => ServerMessage::Response {
                                response: ServerResponse::DeviceOperation {
                                    reply: device_service::Reply::Text("Created".into()),
                                },
                            },
                            MakeWorktree::MakeAndRefuse => ServerMessage::Error(ProtocolError {
                                code: ProtocolErrorCode::InvalidRequest,
                                message: format!("a branch named '{branch}' already exists"),
                                retryable: false,
                            }),
                            MakeWorktree::MakeAndLose | MakeWorktree::Lose => break,
                        }
                    }
                    ClientRequest::Agent {
                        operation: Operation::Submit(submit),
                        ..
                    } => match start {
                        Start::Accept => ServerMessage::Response {
                            response: ServerResponse::Agent(Reply::Accepted(accepted(submit))),
                        },
                        Start::Refuse => ServerMessage::Error(ProtocolError {
                            code: ProtocolErrorCode::InvalidRequest,
                            message: "No such directory".into(),
                            retryable: false,
                        }),
                        Start::Lose => break,
                    },
                    request => panic!("unexpected request {request:?}"),
                };
                write_frame(&mut writer, &envelope(request.request_id, message)).unwrap();
            }
            asked
        })
    }
}

fn envelope(request_id: u64, message: ServerMessage) -> ServerEnvelope {
    ServerEnvelope {
        version: PROTOCOL_VERSION,
        request_id: Some(request_id),
        proof: proof(),
        message,
    }
}

fn accepted(submit: Submit) -> Accepted {
    let Destination::New(spec) = submit.destination else {
        panic!("a new agent");
    };
    let placement = spec.target.placement.clone().unwrap();
    let agent = Agent {
        name: None,
        id: cagents::model::AgentId::new(),
        origin: Origin::User,
        spec,
        placement,
        session: None,
        console: None,
        created_ms: 0,
        closed: false,
    };
    let run = Run {
        id: cagents::model::RunId::new(),
        agent: agent.id,
        state: State::Accepted,
        revision: 0,
        accepted_ms: 0,
        started_ms: None,
        finished_ms: None,
        provider_key: None,
        result: Default::default(),
    };
    Accepted {
        agent,
        run,
        created: true,
    }
}

fn code(
    answer: (Result<Done, api::Error>, Vec<ClientRequest>),
) -> (api::ErrorCode, Vec<ClientRequest>) {
    let (done, asked) = answer;
    (done.expect_err("a refusal").code, asked)
}

/// Requests that only read: the model, and which CLIs are installed.
fn only_reads(asked: &[ClientRequest]) -> bool {
    asked.iter().all(|request| {
        matches!(
            request,
            ClientRequest::ReadWorkspaceModel
                | ClientRequest::DeviceOperation {
                    operation: device_service::Operation::AccountsRead
                }
        )
    })
}

fn forbid_bypass(directory: &Path) {
    std::fs::create_dir_all(directory.join(".claude")).unwrap();
    std::fs::write(
        directory.join(".claude/settings.local.json"),
        r#"{"permissions":{"disableBypassPermissionsMode":"disable"}}"#,
    )
    .unwrap();
}

#[test]
fn options_offer_what_a_new_conversation_on_the_desktop_offers() {
    let computer = Computer::new();
    forbid_bypass(&computer.checkout.main);
    let (done, asked) = computer.ask("work.options", json!({"project": computer.project_id()}));
    let Done::Options(options) = done.unwrap() else {
        panic!("options");
    };
    // The CLIs the daemon doesn't find aren't offered; Codex is the default.
    let ids: Vec<_> = options.providers.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, ["claude", "codex"]);
    assert_eq!(options.default_provider.as_deref(), Some("codex"));
    let claude = &options.providers[0];
    assert_eq!(claude.label, "Claude Code");
    assert_eq!(
        claude.surfaces,
        [api::Surface::Chat, api::Surface::Terminal]
    );
    let modes: Vec<_> = claude
        .permission_modes
        .iter()
        .map(|m| m.id.as_str())
        .collect();
    // Policy in the project forbids bypassing permissions.
    assert_eq!(modes, ["manual", "acceptEdits", "auto", "plan", "dontAsk"]);
    assert_eq!(
        claude.default_permission_mode.as_deref(),
        Some("acceptEdits")
    );
    assert!(options.can_create_worktrees);
    assert_eq!(options.worktrees, ["feature"]);
    assert!(only_reads(&asked), "{asked:?}");

    let (done, _) = computer.ask(
        "work.options",
        json!({"project": computer.folder.path().to_string_lossy()}),
    );
    let Done::Options(folder) = done.unwrap() else {
        panic!("options");
    };
    assert!(!folder.can_create_worktrees);
    assert!(folder.worktrees.is_empty());
}

#[test]
fn a_provider_turned_off_is_not_offered_and_the_first_offered_is_the_default() {
    let mut computer = Computer::new();
    computer.settings.set_uses_provider(Provider::Codex, false);
    let (done, _) = computer.ask("work.options", json!({"project": computer.project_id()}));
    let Done::Options(options) = done.unwrap() else {
        panic!("options");
    };
    let ids: Vec<_> = options.providers.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, ["claude"]);
    assert_eq!(options.default_provider.as_deref(), Some("claude"));
}

#[test]
fn a_project_is_named_only_by_an_open_projects_id_never_opened_by_path() {
    let computer = Computer::new();
    let main = computer.checkout.main.to_string_lossy().into_owned();
    let elsewhere = computer.checkout.directory.path().join("other");
    std::fs::create_dir(&elsewhere).unwrap();
    for project in [
        CLOSED.to_owned(),
        // A checkout of the open project, rather than its ID.
        main.clone(),
        format!("{main}/"),
        format!("{}/../repo/.git", computer.checkout.main.display()),
        // A real directory that no project is.
        elsewhere.to_string_lossy().into_owned(),
        "/".into(),
        String::new(),
    ] {
        for (op, params) in [
            ("work.options", json!({"project": project})),
            (
                "worktree.create",
                json!({"project": project, "branch": "topic"}),
            ),
            (
                "channel.create",
                json!({"project": project, "channel": ChannelId::new().to_string()}),
            ),
        ] {
            let (code, asked) = code(computer.ask(op, params));
            assert_eq!(code, api::ErrorCode::NotFound, "{op} {project}");
            // Nothing was opened, created or changed.
            assert_eq!(asked, [ClientRequest::ReadWorkspaceModel], "{op} {project}");
        }
    }
}

#[test]
fn a_new_worktree_is_made_as_the_desktop_makes_one_and_a_retry_finds_it() {
    let computer = Computer::new();
    let (done, asked) = computer.ask(
        "worktree.create",
        json!({"project": computer.project_id(), "branch": "topic/fix"}),
    );
    assert_eq!(done.unwrap(), Done::Worktree("topic/fix".into()));
    assert_eq!(
        asked,
        [
            ClientRequest::ReadWorkspaceModel,
            ClientRequest::DeviceOperation {
                operation: device_service::Operation::Git {
                    root: computer.checkout.main.clone(),
                    operation: device_service::GitOperation::CreateWorktree {
                        name: "topic-fix".into(),
                        branch: "topic/fix".into(),
                    },
                },
            },
        ]
    );

    assert!(computer.checkout.main.join(".worktrees/topic-fix").is_dir());
    let (done, _) = computer.ask("work.options", json!({"project": computer.project_id()}));
    let Done::Options(options) = done.unwrap() else {
        panic!("options");
    };
    assert_eq!(options.worktrees, ["feature", "topic/fix"]);

    // The project already has a worktree on `feature`.
    let (done, asked) = computer.ask(
        "worktree.create",
        json!({"project": computer.project_id(), "branch": "feature"}),
    );
    assert_eq!(done.unwrap(), Done::Worktree("feature".into()));
    assert_eq!(asked, [ClientRequest::ReadWorkspaceModel]);
}

#[test]
fn a_worktree_needs_a_git_project_and_a_branch_its_folder_can_be_named_for() {
    let computer = Computer::new();
    let (code_, asked) = code(computer.ask(
        "worktree.create",
        json!({"project": computer.folder.path().to_string_lossy(), "branch": "topic"}),
    ));
    assert_eq!(code_, api::ErrorCode::BadRequest);
    assert_eq!(asked, [ClientRequest::ReadWorkspaceModel]);
    for branch in [
        "",
        " topic",
        "topic\n",
        "-topic",
        "a b",
        &"x".repeat(81),
        "..",
    ] {
        let (code_, asked) = code(computer.ask(
            "worktree.create",
            json!({"project": computer.project_id(), "branch": branch}),
        ));
        assert_eq!(code_, api::ErrorCode::BadRequest, "{branch:?}");
        assert!(asked.is_empty(), "{branch:?}");
    }
}

#[test]
fn a_channel_is_made_in_the_project_by_the_phones_id_and_a_retry_changes_nothing() {
    let mut computer = Computer::new();
    let id = ChannelId::new();
    let params = json!({
        "project": computer.project_id(),
        "channel": id.to_string(),
        "title": "  Fix login  ",
        "worktree": "feature",
    });
    let (done, asked) = computer.ask("channel.create", params.clone());
    assert_eq!(done.unwrap(), Done::Channel(id));
    assert_eq!(
        asked,
        [
            ClientRequest::ReadWorkspaceModel,
            ClientRequest::EditWorkspaceModel {
                edit: ModelEdit::CreateChannel {
                    id,
                    repository: computer.checkout.repository.clone(),
                    title: "Fix login".into(),
                    title_source: ChannelTitleSource::Manual,
                    checkout: Some(computer.checkout.linked.clone()),
                },
            },
        ]
    );

    // Without a worktree it works in the main checkout; without a title it
    // waits for its first conversation to name it.
    let other = ChannelId::new();
    let (_, asked) = computer.ask(
        "channel.create",
        json!({"project": computer.project_id(), "channel": other.to_string()}),
    );
    assert_eq!(
        asked[1],
        ClientRequest::EditWorkspaceModel {
            edit: ModelEdit::CreateChannel {
                id: other,
                repository: computer.checkout.repository.clone(),
                title: String::new(),
                title_source: ChannelTitleSource::Manual,
                checkout: None,
            },
        }
    );

    // The first went through and its reply was lost.
    computer.model.channels.push(ModelChannel {
        id,
        repository: computer.checkout.repository.clone(),
        title: "Fix login".into(),
        title_source: ChannelTitleSource::Manual,
        ordinal: 1,
        checkout: Some(computer.checkout.linked.clone()),
        internal: false,
    });
    let (done, asked) = computer.ask("channel.create", params);
    assert_eq!(done.unwrap(), Done::Channel(id));
    assert_eq!(asked, [ClientRequest::ReadWorkspaceModel]);
}

#[test]
fn a_channel_id_in_use_elsewhere_or_deleted_is_not_taken() {
    let mut computer = Computer::new();
    let folder = computer.folder.path().to_path_buf();
    let foreign = computer.channel(&folder, None, false);
    let repository = computer.checkout.repository.clone();
    let internal = computer.channel(&repository, None, true);
    for id in [foreign, internal] {
        let (code_, asked) = code(computer.ask(
            "channel.create",
            json!({"project": computer.project_id(), "channel": id.to_string()}),
        ));
        assert_eq!(code_, api::ErrorCode::NotAllowed);
        assert_eq!(asked, [ClientRequest::ReadWorkspaceModel]);
    }

    let deleted = ChannelId::new();
    computer.deleted = Some(deleted);
    let (code_, _) = code(computer.ask(
        "channel.create",
        json!({"project": computer.project_id(), "channel": deleted.to_string()}),
    ));
    assert_eq!(code_, api::ErrorCode::NotFound);
}

#[test]
fn a_channel_works_only_in_one_of_its_projects_worktrees() {
    let computer = Computer::new();
    let elsewhere = CheckoutFixture::new();
    for (project, worktree) in [
        (computer.project_id(), "nope".to_owned()),
        // Another repository's worktree on a branch of the same name.
        (
            computer.project_id(),
            elsewhere.linked.to_string_lossy().into_owned(),
        ),
        (
            computer.checkout.linked.to_string_lossy().into_owned(),
            "feature".into(),
        ),
        // A folder has no worktrees.
        (
            computer.folder.path().to_string_lossy().into_owned(),
            "feature".into(),
        ),
    ] {
        let (code_, asked) = code(computer.ask(
            "channel.create",
            json!({"project": project, "channel": ChannelId::new().to_string(), "worktree": worktree}),
        ));
        assert_eq!(code_, api::ErrorCode::NotFound, "{project} {worktree}");
        assert_eq!(asked, [ClientRequest::ReadWorkspaceModel]);
    }
}

#[test]
fn a_channel_needs_a_uuid_and_a_one_line_title() {
    let computer = Computer::new();
    for (channel, title) in [
        ("general".to_owned(), String::new()),
        (ChannelId::new().to_string(), "two\nlines".into()),
        (
            ChannelId::new().to_string(),
            "x".repeat(MAX_TITLE_CHARS + 1),
        ),
    ] {
        let (code_, asked) = code(computer.ask(
            "channel.create",
            json!({"project": computer.project_id(), "channel": channel, "title": title}),
        ));
        assert_eq!(code_, api::ErrorCode::BadRequest);
        assert!(asked.is_empty());
    }
}

fn start_params(channel: ChannelId, provider: &str) -> serde_json::Value {
    json!({
        "channel": channel.to_string(),
        "surface": "chat",
        "provider": provider,
        "prompt": "Fix the login page",
        "idempotency_key": "2f1f0a1e-31a4-4b8e-9d2a-2b0c4f6a7e11",
    })
}

#[test]
fn an_agent_starts_in_its_channels_worktree_as_cagents_agent_spawn_starts_one() {
    let mut computer = Computer::new();
    let repository = computer.checkout.repository.clone();
    let channel = computer.channel(&repository, Some(computer.checkout.linked.clone()), false);
    let (done, asked) = computer.ask("session.start", start_params(channel, "claude"));
    let Done::Started { agent, session } = done.unwrap() else {
        panic!("started");
    };
    assert!(session.is_none());
    let expected = Submit {
        name: None,
        destination: Destination::New(Spec {
            provider: Provider::Claude,
            account: None,
            target: Target {
                repository: repository.clone(),
                directory: computer.checkout.linked.clone(),
                placement: Some(Placement::Channel(channel)),
            },
            surface: cagents::agent_execution::Surface::Chat,
            model: Some("opus".into()),
            // The mode last chosen for Claude, as the desktop starts in.
            permission_mode: Some("acceptEdits".into()),
            reasoning_effort: Some("high".into()),
        }),
        prompt: "Fix the login page".into(),
        idempotency_key: "2f1f0a1e-31a4-4b8e-9d2a-2b0c4f6a7e11".into(),
    };
    let [
        ClientRequest::ReadWorkspaceModel,
        ClientRequest::DeviceOperation { .. },
        ClientRequest::Agent {
            authority,
            operation,
        },
    ] = &asked[..]
    else {
        panic!("{asked:?}");
    };
    assert_eq!(*authority, Authority::default());
    assert_eq!(*operation, Operation::Submit(expected.clone()));
    assert!(uuid::Uuid::parse_str(&agent).is_ok());

    // A retry asks for the same start, which the daemon answers once.
    let (_, again) = computer.ask("session.start", start_params(channel, "claude"));
    assert_eq!(again, asked);

    // In the main checkout, on a terminal, in a mode the phone chose.
    let main = computer.channel(&repository, None, false);
    let mut params = start_params(main, "claude");
    params["surface"] = json!("terminal");
    params["permission_mode"] = json!("plan");
    let (_, asked) = computer.ask("session.start", params);
    let Some(ClientRequest::Agent {
        operation:
            Operation::Submit(Submit {
                destination: Destination::New(spec),
                ..
            }),
        ..
    }) = asked.last()
    else {
        panic!("{asked:?}");
    };
    assert_eq!(spec.target.directory, computer.checkout.main);
    assert_eq!(spec.surface, cagents::agent_execution::Surface::Terminal);
    assert_eq!(spec.permission_mode.as_deref(), Some("plan"));
}

#[test]
fn an_agent_starts_only_in_a_listed_channel_of_an_open_project() {
    let mut computer = Computer::new();
    let repository = computer.checkout.repository.clone();
    let internal = computer.channel(&repository, None, true);
    let closed = computer.channel(Path::new(CLOSED), None, false);
    let unprojected = computer.channel(Path::new("/nowhere/.git"), None, false);
    let removed = computer.channel(
        &repository,
        Some(computer.checkout.directory.path().join("gone")),
        false,
    );
    for channel in [ChannelId::new(), internal, closed, unprojected] {
        let (code_, asked) = code(computer.ask("session.start", start_params(channel, "claude")));
        assert_eq!(code_, api::ErrorCode::NotFound);
        assert_eq!(asked, [ClientRequest::ReadWorkspaceModel]);
    }
    // A channel whose worktree was removed has nowhere to work.
    let (code_, asked) = code(computer.ask("session.start", start_params(removed, "claude")));
    assert_eq!(code_, api::ErrorCode::NotFound);
    assert!(only_reads(&asked));
}

#[test]
fn an_agent_starts_only_on_an_offered_provider_in_an_allowed_mode() {
    let mut computer = Computer::new();
    forbid_bypass(&computer.checkout.main);
    computer.settings.set_uses_provider(Provider::Codex, false);
    let repository = computer.checkout.repository.clone();
    let channel = computer.channel(&repository, None, false);
    let refused = |computer: &Computer, params| {
        let (code_, asked) = code(computer.ask("session.start", params));
        assert!(only_reads(&asked), "{asked:?}");
        code_
    };
    // Unknown, turned off, not installed, or not named by its ID.
    for provider in ["gpt", "codex", "antigravity", "muse", "omp", "Claude", ""] {
        assert_eq!(
            refused(&computer, start_params(channel, provider)),
            api::ErrorCode::BadRequest,
            "{provider}"
        );
    }
    let mut forbidden = start_params(channel, "claude");
    forbidden["permission_mode"] = json!("bypassPermissions");
    assert_eq!(refused(&computer, forbidden), api::ErrorCode::NotAllowed);
    // Another provider's mode.
    let mut unknown = start_params(channel, "claude");
    unknown["permission_mode"] = json!("yolo");
    assert_eq!(refused(&computer, unknown), api::ErrorCode::BadRequest);
}

#[test]
fn an_agent_start_needs_a_message_and_a_uuid_key() {
    let mut computer = Computer::new();
    let repository = computer.checkout.repository.clone();
    let channel = computer.channel(&repository, None, false);
    let mut cases = Vec::new();
    for key in [
        "",
        "retry-1",
        "cagents-message:2f1f0a1e-31a4-4b8e-9d2a-2b0c4f6a7e11",
    ] {
        let mut params = start_params(channel, "claude");
        params["idempotency_key"] = json!(key);
        cases.push(params);
    }
    for prompt in ["", "  \n"] {
        let mut params = start_params(channel, "claude");
        params["prompt"] = json!(prompt);
        cases.push(params);
    }
    let mut params = start_params(channel, "claude");
    params["prompt"] = json!("x".repeat(cagents::agent_execution::MAX_PROMPT_BYTES + 1));
    cases.push(params);
    let mut params = start_params(channel, "claude");
    params["surface"] = json!("hologram");
    cases.push(params);
    for params in cases {
        let (code_, asked) = code(computer.ask("session.start", params.clone()));
        assert_eq!(code_, api::ErrorCode::BadRequest, "{params}");
        assert!(
            !asked
                .iter()
                .any(|request| matches!(request, ClientRequest::Agent { .. })),
            "{params}"
        );
    }
}

#[test]
fn a_start_the_daemon_refused_says_why_and_one_whose_answer_was_lost_may_have_happened() {
    let mut computer = Computer::new();
    let repository = computer.checkout.repository.clone();
    let channel = computer.channel(&repository, None, false);
    computer.start = Start::Refuse;
    let (done, _) = computer.ask("session.start", start_params(channel, "claude"));
    let error = done.unwrap_err();
    assert_eq!(error.code, api::ErrorCode::BadRequest);
    assert!(
        error.message.contains("No such directory"),
        "{}",
        error.message
    );

    computer.start = Start::Lose;
    let (code_, asked) = code(computer.ask("session.start", start_params(channel, "claude")));
    assert_eq!(code_, api::ErrorCode::OutcomeUnknown);
    assert!(matches!(asked.last(), Some(ClientRequest::Agent { .. })));
}

#[test]
fn the_bridge_answers_a_start_on_a_connection_of_its_own() {
    use super::super::{Bridge, Outbox, Outgoing};
    let computer = Computer::new();
    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("daemon");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let (bridge_end, daemon_end) = UnixStream::pair().unwrap();
    let main = computer.daemon(daemon_end);
    let control = ControlClient::from_stream(bridge_end).unwrap();
    let (outbox, lines) = Outbox::new();
    let mut bridge = Bridge::new(socket, control, outbox, None);
    let settings = computer.settings.clone();
    bridge.settings = Arc::new(move || settings.clone());
    let channel = ChannelId::new();
    let line = json!({
        "type": "request",
        "id": 4,
        "op": "channel.create",
        "params": {"project": computer.project_id(), "channel": channel.to_string()},
    })
    .to_string();
    // Answered later, off the bridge's loop.
    assert_eq!(bridge.handle(line.as_bytes()), None);
    let (stream, _) = listener.accept().unwrap();
    let asked = computer.daemon(stream).join().unwrap();
    assert!(matches!(
        &asked[..],
        [
            ClientRequest::ReadWorkspaceModel,
            ClientRequest::EditWorkspaceModel { .. }
        ]
    ));
    let Outgoing::Line(told) = lines
        .outgoing
        .recv_timeout(Duration::from_secs(10))
        .unwrap()
    else {
        panic!("expected a line for the phone");
    };
    assert_eq!(
        serde_json::to_value(told).unwrap(),
        json!({"type": "ok", "id": 4, "channel": channel.to_string()})
    );
    drop(bridge);
    // The bridge's own connection carried none of it.
    assert!(main.join().unwrap().is_empty());
}

#[test]
fn a_worktree_whose_answer_was_lost_is_found_when_asked_again() {
    let mut computer = Computer::new();
    let ask = |computer: &Computer, branch: &str| {
        computer.ask(
            "worktree.create",
            json!({"project": computer.project_id(), "branch": branch}),
        )
    };
    computer.make_worktree = MakeWorktree::Lose;
    let (code_, _) = code(ask(&computer, "lost"));
    assert_eq!(code_, api::ErrorCode::OutcomeUnknown);
    // Made, though its answer was lost.
    computer.make_worktree = MakeWorktree::MakeAndLose;
    let (done, _) = ask(&computer, "lost");
    assert_eq!(done.unwrap(), Done::Worktree("lost".into()));
    computer.make_worktree = MakeWorktree::Make;
    let (done, asked) = ask(&computer, "lost");
    assert_eq!(done.unwrap(), Done::Worktree("lost".into()));
    assert_eq!(asked, [ClientRequest::ReadWorkspaceModel]);

    // A repeat sent while the first was still being made is refused by
    // Git, and answers with what the first made.
    computer.make_worktree = MakeWorktree::MakeAndRefuse;
    let (done, _) = ask(&computer, "raced");
    assert_eq!(done.unwrap(), Done::Worktree("raced".into()));
}

#[test]
fn a_repository_without_a_main_checkout_offers_no_worktree_or_start_there() {
    let mut computer = Computer::new();
    let separate = tempfile::tempdir().unwrap();
    let checkout = separate.path().join("checkout");
    std::fs::create_dir(&checkout).unwrap();
    let metadata = separate.path().join("metadata");
    git(
        &checkout,
        &[
            "init",
            "--quiet",
            "--separate-git-dir",
            &metadata.to_string_lossy(),
        ],
    );
    let metadata = std::fs::canonicalize(metadata).unwrap();
    computer.model.projects.push(ModelProject {
        repository: metadata.clone(),
        name: "separate".into(),
        kind: ProjectKind::Git,
        ordinal: 4,
    });
    let project = metadata.to_string_lossy().into_owned();
    let (done, _) = computer.ask("work.options", json!({"project": project}));
    let Done::Options(options) = done.unwrap() else {
        panic!("options");
    };
    assert!(!options.can_create_worktrees);
    let (code_, asked) = code(computer.ask(
        "worktree.create",
        json!({"project": project, "branch": "topic"}),
    ));
    assert_eq!(code_, api::ErrorCode::BadRequest);
    assert_eq!(asked, [ClientRequest::ReadWorkspaceModel]);
    let channel = computer.channel(&metadata, None, false);
    let (code_, asked) = code(computer.ask("session.start", start_params(channel, "claude")));
    assert_eq!(code_, api::ErrorCode::NotFound);
    assert_eq!(asked, [ClientRequest::ReadWorkspaceModel]);
}

#[test]
fn options_for_a_worktree_read_its_own_policy() {
    let computer = Computer::new();
    forbid_bypass(&computer.checkout.main);
    let bypass = |params| {
        let (done, _) = computer.ask("work.options", params);
        let Done::Options(options) = done.unwrap() else {
            panic!("options");
        };
        options.providers[0]
            .permission_modes
            .iter()
            .any(|mode| mode.id == "bypassPermissions")
    };
    assert!(!bypass(json!({"project": computer.project_id()})));
    assert!(bypass(
        json!({"project": computer.project_id(), "worktree": "feature"})
    ));
    let (code_, _) = code(computer.ask(
        "work.options",
        json!({"project": computer.project_id(), "worktree": "nope"}),
    ));
    assert_eq!(code_, api::ErrorCode::NotFound);
}

#[test]
fn a_channel_repeated_after_its_worktree_went_is_still_made_but_not_elsewhere() {
    let mut computer = Computer::new();
    let id = ChannelId::new();
    computer.model.channels.push(ModelChannel {
        id,
        repository: computer.checkout.repository.clone(),
        title: String::new(),
        title_source: ChannelTitleSource::Manual,
        ordinal: 1,
        checkout: Some(computer.checkout.linked.clone()),
        internal: false,
    });
    let ask = |computer: &Computer, worktree: Option<&str>| {
        code(computer.ask(
            "channel.create",
            json!({"project": computer.project_id(), "channel": id.to_string(), "worktree": worktree}),
        ))
    };
    // The same ID asked for in the main checkout names another channel.
    assert_eq!(ask(&computer, None).0, api::ErrorCode::NotAllowed);
    git(
        &computer.checkout.main,
        &[
            "worktree",
            "remove",
            &computer.checkout.linked.to_string_lossy(),
        ],
    );
    let (done, asked) = computer.ask(
        "channel.create",
        json!({"project": computer.project_id(), "channel": id.to_string(), "worktree": "feature"}),
    );
    assert_eq!(done.unwrap(), Done::Channel(id));
    assert_eq!(asked, [ClientRequest::ReadWorkspaceModel]);
}

#[test]
fn a_start_while_another_is_under_way_waits_its_turn() {
    use super::super::{Bridge, Outbox, Outgoing};
    let computer = Computer::new();
    let (bridge_end, daemon_end) = UnixStream::pair().unwrap();
    let main = computer.daemon(daemon_end);
    let control = ControlClient::from_stream(bridge_end).unwrap();
    let (outbox, lines) = Outbox::new();
    let root = tempfile::tempdir().unwrap();
    let mut bridge = Bridge::new(root.path().join("daemon"), control, outbox, None);
    let _under_way = bridge.work_slot.clone();
    let line = json!({
        "type": "request",
        "id": 9,
        "op": "work.options",
        "params": {"project": computer.project_id()},
    })
    .to_string();
    assert_eq!(bridge.handle(line.as_bytes()), None);
    let Outgoing::Line(api::ServerLine::Error { id, error }) = lines
        .outgoing
        .recv_timeout(Duration::from_secs(10))
        .unwrap()
    else {
        panic!("expected an error for the phone");
    };
    assert_eq!(id, Some(9));
    assert_eq!(error.code, api::ErrorCode::Unavailable);
    drop(bridge);
    assert!(main.join().unwrap().is_empty());
}
