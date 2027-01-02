use super::{super::files, *};
use std::{
    os::unix::net::UnixStream,
    path::Path,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use cagents::{
    agent_execution::{Accepted, Agent, Origin, Run, State, Submitted},
    chat::draft_commands,
    model::{BootId, HostIncarnation, HostSessionId, HostSessionProof},
    terminal::ipc::{
        ClientEnvelope, ClientRequest, FrameCodec, MAX_FRAME_BYTES, PROTOCOL_VERSION,
        ProtocolError, ProtocolErrorCode, ServerEnvelope, ServerMessage, ServerResponse,
        capabilities::Capabilities,
        named::{
            AccountModels, Frame, ListedModels, NamedEnvelope, Operation as _, StartAttached,
            StartAttachedReply,
        },
        read_frame, write_frame,
    },
    workspace_model::{CheckoutFixture, ModelChannel},
};
use serde_json::json;

/// What the phone finds and goes on with in the computer's histories, on the
/// same fake computer.
#[path = "history_tests.rs"]
mod history;

/// A pairing that allows starting work.
const ALL: super::super::Scope = super::super::Scope {
    start_work: true,
    publish: true,
    merge: true,
};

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
    /// Answers with something other than the start's acceptance.
    Other,
    /// Refuses it as a start whose key an earlier, other start used.
    Different,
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
    /// Refuses without making it, as when Git can't.
    Refuse,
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
    /// What the daemon's Accounts says.
    accounts: serde_json::Value,
    /// What its accounts list when asked, what Accounts says from then on
    /// where that changes it, and which were asked.
    models: ListedModels,
    accounts_renewed: Option<serde_json::Value>,
    models_asked: Arc<Mutex<Vec<AccountId>>>,
    start: Start,
    /// The starts whose first message carries files, as the daemon got them.
    attached: Arc<Mutex<Vec<StartAttached>>>,
    /// The person's home, as the daemon's environment names it.
    home: PathBuf,
    /// What a new chat can begin with, the skills on disk where they can be
    /// read, and the places the daemon was asked about.
    commands: draft_commands::Offered,
    skills: Option<Vec<cagents::chat::Skill>>,
    commands_asked: Arc<Mutex<Vec<draft_commands::Place>>>,
    make_worktree: MakeWorktree,
    /// A channel creation the daemon keeps out of the model, as it does
    /// a deleted channel's ID.
    deleted: Option<ChannelId>,
    /// What each search of the histories finds, in turn.
    histories: Vec<cagents::conversation_search::Found>,
    /// What an idempotency key started before.
    submitted: Option<Submitted>,
    /// What each read of the accepted run says, in turn.
    runs: Vec<(Agent, Run)>,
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
            accounts: json!({
                "installed": {"Claude": true, "Codex": true, "Antigravity": false, "Muse": false, "Omp": false, "OpenCode": false, "Vibe": false},
                "registry": cagents::account::registry::Registry::default(),
                "homes": null,
            }),
            models: ListedModels::new(),
            accounts_renewed: None,
            models_asked: Arc::default(),
            start: Start::Accept,
            attached: Arc::default(),
            home: "/home/person".into(),
            commands: draft_commands::Offered::default(),
            skills: Some(Vec::new()),
            commands_asked: Arc::default(),
            make_worktree: MakeWorktree::Make,
            deleted: None,
            histories: Vec::new(),
            submitted: None,
            runs: Vec::new(),
        }
    }

    fn project_id(&self) -> String {
        self.checkout.repository.to_string_lossy().into_owned()
    }

    /// What the daemon is asked for a worktree that is there already.
    fn finds_a_worktree(&self) -> [ClientRequest; 2] {
        [
            ClientRequest::ReadWorkspaceModel,
            ClientRequest::DeviceOperation {
                operation: device_service::Operation::Git {
                    root: self.checkout.main.clone(),
                    operation: device_service::GitOperation::Worktrees,
                },
            },
        ]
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
            agent_title: None,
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
        self.ask_with(op, params, &files::Files::default())
    }

    /// [`Self::ask`] from a phone that staged `files`.
    fn ask_with(
        &self,
        op: &str,
        params: serde_json::Value,
        files: &files::Files,
    ) -> (Result<Done, api::Error>, Vec<ClientRequest>) {
        let call: api::Call = serde_json::from_value(json!({"op": op, "params": params})).unwrap();
        let mut request = match Request::of(call).expect("a start-work call") {
            Ok(request) => request,
            Err(error) => return (Err(error), Vec::new()),
        };
        request.take_files(files);
        let (bridge_end, daemon_end) = UnixStream::pair().unwrap();
        let daemon = self.daemon(daemon_end);
        let mut control = ControlClient::from_stream(bridge_end).unwrap();
        let done = request.run(&mut control, &self.settings);
        drop(control);
        (done, daemon.join().unwrap())
    }

    fn daemon(&self, stream: UnixStream) -> thread::JoinHandle<Vec<ClientRequest>> {
        let mut model = self.model.clone();
        let mut accounts = self.accounts.clone();
        let models = self.models.clone();
        let accounts_renewed = self.accounts_renewed.clone();
        let models_asked = Arc::clone(&self.models_asked);
        let start = self.start;
        let attached = Arc::clone(&self.attached);
        let home = self.home.clone();
        let commands = self.commands.clone();
        let skills = self.skills.clone();
        let commands_asked = Arc::clone(&self.commands_asked);
        let make_worktree = self.make_worktree;
        let deleted = self.deleted;
        let mut histories = self.histories.clone().into_iter();
        let submitted = self.submitted.clone();
        let mut runs = self.runs.clone().into_iter();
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
            while let Ok(Some(frame)) =
                FrameCodec::new(MAX_FRAME_BYTES).read_decoding(&mut reader, Frame::decode)
            {
                let request: ClientEnvelope = match frame {
                    Frame::Baseline(request) => request,
                    Frame::Named(named)
                        if named.capability() == Some(StartAttached::CAPABILITY) =>
                    {
                        let asked: StartAttached = named.decode_payload().unwrap();
                        attached.lock().unwrap().push(asked.clone());
                        match start {
                            Start::Accept => {
                                let started = NamedEnvelope::new(
                                    PROTOCOL_VERSION,
                                    named.request_id,
                                    proof(),
                                    StartAttached::CAPABILITY,
                                    StartAttachedReply {
                                        accepted: accepted(asked.request),
                                    },
                                )
                                .unwrap();
                                write_frame(&mut writer, &started.wire()).unwrap();
                                continue;
                            }
                            Start::Refuse => {
                                let refusal = ServerMessage::Error(ProtocolError {
                                    code: ProtocolErrorCode::InvalidRequest,
                                    message: "No such directory".into(),
                                    retryable: false,
                                });
                                write_frame(&mut writer, &envelope(named.request_id, refusal))
                                    .unwrap();
                                continue;
                            }
                            _ => break,
                        }
                    }
                    Frame::Named(named)
                        if named.capability() == Some(draft_commands::Request::CAPABILITY) =>
                    {
                        let draft_commands::Request(place) = named.decode_payload().unwrap();
                        commands_asked.lock().unwrap().push(place);
                        let offered = NamedEnvelope::new(
                            PROTOCOL_VERSION,
                            named.request_id,
                            proof(),
                            draft_commands::Request::CAPABILITY,
                            commands.clone(),
                        )
                        .unwrap();
                        write_frame(&mut writer, &offered.wire()).unwrap();
                        continue;
                    }
                    Frame::Named(named) => {
                        let AccountModels { accounts: asked } = named.decode_payload().unwrap();
                        models_asked.lock().unwrap().extend(asked);
                        accounts = accounts_renewed.clone().unwrap_or(accounts);
                        let listed = NamedEnvelope::new(
                            PROTOCOL_VERSION,
                            named.request_id,
                            proof(),
                            AccountModels::CAPABILITY,
                            serde_json::to_string(&models).unwrap(),
                        )
                        .unwrap();
                        write_frame(&mut writer, &listed.wire()).unwrap();
                        continue;
                    }
                };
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
                                agent_title: None,
                            });
                        }
                        ServerMessage::Response {
                            response: ServerResponse::WorkspaceModel {
                                model: model.clone(),
                            },
                        }
                    }
                    ClientRequest::DeviceOperation {
                        operation: device_service::Operation::Home,
                    } => ServerMessage::Response {
                        response: ServerResponse::DeviceOperation {
                            reply: device_service::Reply::Home {
                                path: home.clone(),
                                shell: "/bin/sh".into(),
                                environment: Provider::ALL
                                    .into_iter()
                                    .map(|provider| {
                                        let home = home.to_string_lossy().into_owned();
                                        (provider, [("HOME".to_owned(), home)].into())
                                    })
                                    .collect(),
                            },
                        },
                    },
                    ClientRequest::DeviceOperation {
                        operation: device_service::Operation::Skills { .. },
                    } => match &skills {
                        Some(skills) => ServerMessage::Response {
                            response: ServerResponse::DeviceOperation {
                                reply: device_service::Reply::Skills(skills.clone()),
                            },
                        },
                        None => ServerMessage::Error(ProtocolError {
                            code: ProtocolErrorCode::InvalidRequest,
                            message: "Permission denied".into(),
                            retryable: false,
                        }),
                    },
                    ClientRequest::DeviceOperation {
                        operation: device_service::Operation::AccountsRead,
                    } => ServerMessage::Response {
                        response: ServerResponse::DeviceOperation {
                            reply: device_service::Reply::Accounts(accounts.clone()),
                        },
                    },
                    ClientRequest::DeviceOperation {
                        operation:
                            device_service::Operation::Git {
                                operation: device_service::GitOperation::Worktrees,
                                ..
                            },
                    } => ServerMessage::Response {
                        response: ServerResponse::DeviceOperation {
                            reply: device_service::Reply::Text(String::new()),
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
                        let refused = ServerMessage::Error(ProtocolError {
                            code: ProtocolErrorCode::InvalidRequest,
                            message: format!("a branch named '{branch}' already exists"),
                            retryable: false,
                        });
                        let folder = root.join(".worktrees").join(name);
                        let make = || {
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
                        };
                        match make_worktree {
                            MakeWorktree::Make => {
                                make();
                                ServerMessage::Response {
                                    response: ServerResponse::DeviceOperation {
                                        reply: device_service::Reply::Text("Created".into()),
                                    },
                                }
                            }
                            MakeWorktree::MakeAndRefuse => {
                                make();
                                refused
                            }
                            MakeWorktree::MakeAndLose => {
                                make();
                                break;
                            }
                            MakeWorktree::Refuse => refused,
                            MakeWorktree::Lose => break,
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
                        Start::Other => ServerMessage::Response {
                            response: ServerResponse::Agent(Reply::Listed(Vec::new())),
                        },
                        Start::Different => ServerMessage::Error(ProtocolError {
                            code: ProtocolErrorCode::InvalidRequest,
                            message:
                                "The idempotency key already identifies a different agent request"
                                    .into(),
                            retryable: false,
                        }),
                    },
                    ClientRequest::DeviceOperation {
                        operation: device_service::Operation::ConversationHistory(_),
                    } => {
                        let found = histories.next().expect("a search's answer");
                        ServerMessage::Response {
                            response: ServerResponse::DeviceOperation {
                                reply: device_service::Reply::ConversationHistory(
                                    json!({ "Search": found }).to_string(),
                                ),
                            },
                        }
                    }
                    ClientRequest::Agent {
                        operation: Operation::Resume(session),
                        ..
                    } => ServerMessage::Response {
                        response: ServerResponse::Agent(Reply::Resumed(history::resumed(&session))),
                    },
                    ClientRequest::Agent {
                        operation: Operation::Submitted(_),
                        ..
                    } => ServerMessage::Response {
                        response: ServerResponse::Agent(Reply::Submitted(
                            submitted.clone().map(Box::new),
                        )),
                    },
                    ClientRequest::Agent {
                        operation: Operation::Run(_),
                        ..
                    } => {
                        let (agent, run) = runs.next().expect("the run's state");
                        ServerMessage::Response {
                            response: ServerResponse::Agent(Reply::Status { agent, run }),
                        }
                    }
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
    let spec = submit.destination.launch().expect("a new agent").clone();
    // The daemon makes the channel of one that names none.
    let placement = spec
        .target
        .placement
        .clone()
        .unwrap_or_else(|| Placement::Channel(ChannelId::new()));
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

/// Requests that only read: the model, which CLIs are installed, and what a
/// key started before.
fn only_reads(asked: &[ClientRequest]) -> bool {
    asked.iter().all(|request| {
        matches!(
            request,
            ClientRequest::ReadWorkspaceModel
                | ClientRequest::DeviceOperation {
                    operation: device_service::Operation::AccountsRead
                }
                | ClientRequest::Agent {
                    operation: Operation::Submitted(_),
                    ..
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
        .offer
        .permission_modes
        .iter()
        .map(|m| m.id.as_str())
        .collect();
    // Policy in the project forbids bypassing permissions.
    assert_eq!(modes, ["manual", "acceptEdits", "auto", "plan", "dontAsk"]);
    // Accepting edits unasked was only used last, in a chat on the computer.
    assert_eq!(claude.offer.default_permission_mode, None);
    // The model and effort last chosen, while no list says otherwise.
    assert_eq!(claude.offer.model.as_deref(), Some("opus"));
    assert_eq!(claude.offer.reasoning.as_deref(), Some("high"));
    assert_eq!(options.providers[1].offer.model, None);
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

/// The phone preselects the harness the computer's settings choose for new
/// agents, and another while every account of that one is signed out (#7755).
#[test]
fn options_preselect_the_harness_new_agents_start_on() {
    let mut computer = Computer::new();
    let default_provider = |computer: &Computer| {
        let (done, _) = computer.ask("work.options", json!({"project": computer.project_id()}));
        let Done::Options(options) = done.unwrap() else {
            panic!("options");
        };
        (options.default_provider, options.default_provider_replaced)
    };
    computer
        .settings
        .set_new_agent_harness(Some(Provider::Claude));
    assert_eq!(default_provider(&computer), (Some("claude".into()), None));
    computer.accounts["signed_out"] = json!(["Claude"]);
    assert_eq!(
        default_provider(&computer),
        (
            Some("codex".into()),
            Some("Claude Code is signed out, so this chat starts on Codex.".into())
        )
    );
}

/// A permission mode the computer can no longer start in gives way to a
/// stricter one, never a freer one, and the phone is told (#7755).
#[test]
fn options_say_when_a_stricter_mode_stands_in_and_when_one_must_be_chosen() {
    let mut computer = Computer::new();
    forbid_bypass(&computer.checkout.main);
    let claude = |computer: &Computer| {
        let (done, _) = computer.ask("work.options", json!({"project": computer.project_id()}));
        let Done::Options(options) = done.unwrap() else {
            panic!("options");
        };
        options.providers.into_iter().next().unwrap().offer
    };
    // Loose modes that were only used last aren't offered to start in, nor
    // said to be replaced.
    for loose in ["acceptEdits", "auto", "bypassPermissions"] {
        computer
            .settings
            .set_chat_permission_mode(Provider::Claude, loose);
        let left_out = claude(&computer);
        assert_eq!(left_out.default_permission_mode, None, "{loose}");
        assert_eq!(left_out.permission_mode_replaced, None, "{loose}");
        assert!(!left_out.must_choose_permission_mode, "{loose}");
    }
    computer
        .settings
        .set_chat_permission_mode(Provider::Claude, "manual");
    assert_eq!(
        claude(&computer).default_permission_mode.as_deref(),
        Some("manual")
    );

    // Nor is one that skips approvals, made the default in a chat there.
    computer
        .settings
        .make_default_permission_mode(Provider::Claude, "bypassPermissions");
    let left_out = claude(&computer);
    assert_eq!(left_out.default_permission_mode, None);
    assert_eq!(left_out.permission_mode_replaced, None);

    // Another one is.
    computer
        .settings
        .make_default_permission_mode(Provider::Claude, "acceptEdits");
    let kept = claude(&computer);
    assert_eq!(kept.default_permission_mode.as_deref(), Some("acceptEdits"));
    assert_eq!(kept.permission_mode_replaced, None);
    assert!(!kept.must_choose_permission_mode);

    // Chosen in the settings of a build that had it hold everywhere, it is
    // still held to what may start here.
    let fixed = |mode: &str| [("claude".to_owned(), mode.to_owned())].into();
    computer.settings.new_agents.permission_modes = Some(fixed("bypassPermissions"));
    let stricter = claude(&computer);
    let mode = stricter.default_permission_mode.as_deref().unwrap();
    assert_ne!(mode, "bypassPermissions");
    assert!(stricter.permission_modes.iter().any(|m| m.id == mode));
    assert!(!stricter.must_choose_permission_mode);
    let said = stricter.permission_mode_replaced.unwrap();
    assert!(said.contains("which is stricter"), "{said}");

    // One this build can't place has nothing known to be stricter.
    computer.settings.new_agents.permission_modes = Some(fixed("future"));
    let unknown = claude(&computer);
    assert_eq!(unknown.default_permission_mode, None);
    assert!(unknown.must_choose_permission_mode);
    let said = unknown.permission_mode_replaced.unwrap();
    assert!(said.contains("Choose its permissions to start"), "{said}");
}

/// Codex starts read-only where nothing sets a mode, and the phone says so by
/// name. Where that isn't known, it leaves the mode to Codex as before.
#[test]
fn options_name_the_read_only_mode_codex_starts_in_when_nothing_sets_one() {
    let mut computer = Computer::new();
    let home = tempfile::tempdir().unwrap();
    computer.accounts["system_homes"] = json!({"Codex": home.path()});
    let codex = |computer: &Computer| {
        let (done, _) = computer.ask("work.options", json!({"project": computer.project_id()}));
        let Done::Options(options) = done.unwrap() else {
            panic!("options");
        };
        let codex = options.providers.into_iter().find(|p| p.id == "codex");
        codex.unwrap().offer
    };
    let offer = codex(&computer);
    assert_eq!(offer.default_permission_mode.as_deref(), Some("readOnly"));
    assert_eq!(offer.permission_mode_replaced, None);
    assert!(!offer.must_choose_permission_mode);

    // Codex's own settings, and its record of a project it was told to
    // trust, start it with more.
    let config = home.path().join("config.toml");
    let main = computer.checkout.main.canonicalize().unwrap();
    for settings in [
        "sandbox_mode = 'workspace-write'".to_owned(),
        "approval_policy = 'never'".to_owned(),
        "sandbox_mode = ".to_owned(),
        format!("[projects.{main:?}]\ntrust_level = 'trusted'\n"),
    ] {
        std::fs::write(&config, &settings).unwrap();
        assert_eq!(codex(&computer).default_permission_mode, None, "{settings}");
    }
    std::fs::remove_file(&config).unwrap();

    // Nor is a mode named in a project that is off, whether or not Codex was
    // told to trust it: sent back, it would count as one the person chose.
    std::fs::create_dir_all(main.join(".codex/rules")).unwrap();
    std::fs::write(main.join(".codex/rules/default.rules"), "").unwrap();
    let folder = main.to_string_lossy().into_owned();
    computer
        .settings
        .project_trust
        .insert(folder.clone(), false);
    for settings in [
        String::new(),
        "approval_policy = 'on-request'\nsandbox_mode = 'read-only'".to_owned(),
        format!("[projects.{main:?}]\ntrust_level = 'trusted'\n"),
    ] {
        std::fs::write(&config, &settings).unwrap();
        assert_eq!(codex(&computer).default_permission_mode, None, "{settings}");
    }
    std::fs::remove_file(&config).unwrap();
    computer.settings.project_trust.remove(&folder);

    // A default the person made stands.
    computer
        .settings
        .make_default_permission_mode(Provider::Codex, "workspaceWrite");
    assert_eq!(
        codex(&computer).default_permission_mode.as_deref(),
        Some("workspaceWrite")
    );
}

/// An account whose home a launch can't record may start with anything, so
/// Codex isn't said to be read-only for it by some other home's settings.
#[test]
fn an_account_that_cannot_be_read_names_no_read_only_mode() {
    use std::os::unix::ffi::OsStringExt;

    let homes = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let account = |path| Account {
        provider: Provider::Codex,
        home: AccountHome::Linked {
            key: uuid::Uuid::new_v4(),
            path,
        },
    };
    let read = account(homes.path().to_owned());
    let unreadable = account(homes.path().join(std::ffi::OsString::from_vec(vec![0xff])));
    let starts =
        |runs_as: RunsAs| runs_as.starts_codex_read_only(project.path(), &AppSettings::default());
    assert!(starts(RunsAs::Fixed(read.clone())));
    assert!(starts(RunsAs::Switched(vec![read.clone()])));
    assert!(!starts(RunsAs::Fixed(unreadable.clone())));
    assert!(!starts(RunsAs::Switched(vec![read, unreadable])));
    assert!(!starts(RunsAs::Switched(Vec::new())));
    assert!(!starts(RunsAs::Unknown));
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
    assert_eq!(asked, computer.finds_a_worktree());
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
        "fix\u{202e}gnp",
        "fix\u{2067}",
        "fix\u{200e}",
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
        agent_title: None,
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
            "invoice\u{202e}fdp.exe".into(),
        ),
        (
            ChannelId::new().to_string(),
            "left\u{2066}right\u{2069}".into(),
        ),
        (ChannelId::new().to_string(), "mark\u{200f}".into()),
        (ChannelId::new().to_string(), "one\u{2028}two".into()),
        (ChannelId::new().to_string(), "pay\u{200b}pal".into()),
        (ChannelId::new().to_string(), "soft\u{ad}hyphen".into()),
        (ChannelId::new().to_string(), "\u{3164}".into()),
        (ChannelId::new().to_string(), "tag\u{e0041}".into()),
        (ChannelId::new().to_string(), "beam\u{1d173}ed".into()),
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
            // What the phone didn't choose is the provider's own default,
            // never what the computer remembers, which the phone may not
            // have shown.
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        }),
        prompt: "Fix the login page".into(),
        idempotency_key: "2f1f0a1e-31a4-4b8e-9d2a-2b0c4f6a7e11".into(),
    };
    let [
        ClientRequest::Agent {
            operation: Operation::Submitted(_),
            ..
        },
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
    params["model"] = json!("opus");
    params["reasoning"] = json!("high");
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
    assert_eq!(spec.model.as_deref(), Some("opus"));
    assert_eq!(spec.reasoning_effort.as_deref(), Some("high"));
}

/// The sheet was open, or its phone too old to say, when the person set a
/// default for new chats: the agent never starts in a mode they weren't shown.
#[test]
fn a_start_that_never_showed_the_default_permission_mode_is_refused() {
    let mut computer = Computer::new();
    let repository = computer.checkout.repository.clone();
    let channel = computer.channel(&repository, None, false);
    // Used last, it is never the default elsewhere.
    let (done, _) = computer.ask("session.start", start_params(channel, "claude"));
    assert!(done.is_ok(), "{done:?}");

    // Nor made the default in a chat there.
    computer
        .settings
        .make_default_permission_mode(Provider::Claude, "bypassPermissions");
    let (done, _) = computer.ask("session.start", start_params(channel, "claude"));
    assert!(done.is_ok(), "{done:?}");

    computer
        .settings
        .make_default_permission_mode(Provider::Claude, "acceptEdits");
    let (done, asked) = computer.ask("session.start", start_params(channel, "claude"));
    let refused = done.unwrap_err();
    assert_eq!(refused.code, api::ErrorCode::NotAllowed);
    assert!(
        refused.message.contains("Choose its permissions to start"),
        "{}",
        refused.message
    );
    assert!(only_reads(&asked), "{asked:?}");

    // Chosen from what the sheet lists, any mode starts it.
    for mode in ["bypassPermissions", "manual"] {
        let mut params = start_params(channel, "claude");
        params["permission_mode"] = json!(mode);
        let (done, _) = computer.ask("session.start", params);
        assert!(done.is_ok(), "{mode}: {done:?}");
    }
    // Another harness has no default to miss.
    let (done, _) = computer.ask("session.start", start_params(channel, "codex"));
    assert!(done.is_ok(), "{done:?}");
}

/// Refused, the person would start over and have two agents on the same work.
#[test]
fn a_start_whose_answer_was_lost_is_found_whatever_the_computer_offers_since() {
    let mut computer = Computer::new();
    let repository = computer.checkout.repository.clone();
    let channel = computer.channel(&repository, None, false);
    let params = start_params(channel, "claude");
    let (_, asked) = computer.ask("session.start", params.clone());
    let Some(ClientRequest::Agent {
        operation: Operation::Submit(request),
        ..
    }) = asked.last()
    else {
        panic!("{asked:?}");
    };
    let earlier = accepted(request.clone());
    let id = earlier.agent.id.to_string();
    computer.submitted = Some(Submitted {
        request: request.clone(),
        accepted: earlier,
    });
    computer
        .settings
        .make_default_permission_mode(Provider::Claude, "acceptEdits");
    let (done, asked) = computer.ask("session.start", params.clone());
    let Ok(Done::Started { agent, .. }) = done else {
        panic!("{done:?}");
    };
    assert_eq!(agent, id);
    assert!(only_reads(&asked), "{asked:?}");

    // The same key with anything else isn't that start.
    for (name, value) in [
        ("prompt", "Fix the signup page"),
        ("permission_mode", "plan"),
        ("surface", "terminal"),
        ("account", "another"),
    ] {
        let mut other = params.clone();
        other[name] = json!(value);
        let (code_, asked) = code(computer.ask("session.start", other));
        assert_eq!(code_, api::ErrorCode::OutcomeUnknown, "{name}");
        assert!(only_reads(&asked), "{asked:?}");
    }
}

/// The phone names a Codex mode as the desktop's draft does, and the agent
/// starts in that mode's launch spelling, which the daemon takes (#7749).
#[test]
fn a_codex_agent_starts_in_the_mode_the_phone_named() {
    let mut computer = Computer::new();
    let repository = computer.checkout.repository.clone();
    let channel = computer.channel(&repository, None, false);
    for (mode, spec_mode) in [
        ("readOnly", "on-request/read-only"),
        ("workspaceWrite", "on-request/workspace-write"),
        ("yolo", "never/danger-full-access"),
    ] {
        let mut params = start_params(channel, "codex");
        params["permission_mode"] = json!(mode);
        params["idempotency_key"] = json!(uuid::Uuid::new_v4().to_string());
        let (done, asked) = computer.ask("session.start", params);
        assert!(done.is_ok(), "{mode}: {done:?}");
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
        assert_eq!(spec.provider, Provider::Codex);
        assert_eq!(spec.permission_mode.as_deref(), Some(spec_mode), "{mode}");
    }
}

/// Antigravity's bypass is a switch of its launch, which a start from the
/// phone names as the desktop's draft does, so the phone offers it and the
/// agent starts with it (#7753).
#[test]
fn antigravity_starts_with_permissions_bypassed_from_the_phone() {
    let mut computer = Computer::new();
    computer.accounts["installed"]["Antigravity"] = json!(true);
    let (done, _) = computer.ask("work.options", json!({"project": computer.project_id()}));
    let Done::Options(options) = done.unwrap() else {
        panic!("options");
    };
    let antigravity = options
        .providers
        .iter()
        .find(|provider| provider.id == "antigravity")
        .expect("Antigravity is offered");
    assert!(
        antigravity
            .offer
            .permission_modes
            .iter()
            .any(|mode| mode.id == "bypassPermissions"),
        "{:?}",
        antigravity.offer.permission_modes
    );

    let repository = computer.checkout.repository.clone();
    let channel = computer.channel(&repository, None, false);
    let mut bypass = start_params(channel, "antigravity");
    bypass["permission_mode"] = json!("bypassPermissions");
    let (done, asked) = computer.ask("session.start", bypass);
    assert!(done.is_ok(), "{done:?}");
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
    assert_eq!(spec.provider, Provider::Antigravity);
    assert_eq!(spec.permission_mode.as_deref(), Some("bypassPermissions"));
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
        assert!(only_reads(&asked), "{asked:?}");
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
        assert!(only_reads(&asked), "{params}: {asked:?}");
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

    // Without the accounts, the start can't name one or read its policy.
    computer.accounts = json!({"installed": {"Claude": true}});
    let (code_, asked) = code(computer.ask("session.start", start_params(channel, "claude")));
    assert_eq!(code_, api::ErrorCode::Unavailable);
    assert!(only_reads(&asked), "{asked:?}");
    computer.accounts = Computer::new().accounts;

    // The daemon read the start in each of these, so it may have started
    // the agent.
    for start in [Start::Lose, Start::Other, Start::Different] {
        computer.start = start;
        let (code_, asked) = code(computer.ask("session.start", start_params(channel, "claude")));
        assert_eq!(code_, api::ErrorCode::OutcomeUnknown);
        assert!(matches!(asked.last(), Some(ClientRequest::Agent { .. })));
    }
}

fn attached_params(channel: ChannelId) -> serde_json::Value {
    let mut params = start_params(channel, "claude");
    params.as_object_mut().unwrap().remove("surface");
    params
}

/// What the person attached is accepted with the start or not at all, and a
/// start whose answer was lost is found again without the files.
#[test]
fn a_start_carries_its_images_and_files_and_a_repeat_needs_neither() {
    let mut computer = Computer::new();
    let repository = computer.checkout.repository.clone();
    let channel = computer.channel(&repository, None, false);
    let upload = uuid::Uuid::new_v4();
    let staged = files::Files::holding(upload, "/fixture/uploads/build.log");
    let mut params = attached_params(channel);
    params["images"] = json!([super::super::details::fixture_image("screen.png")]);
    params["files"] = json!([upload.to_string()]);
    let start = |computer: &Computer, staged: &files::Files| {
        cagents::chat::attachment_assets::with_test_image(|_| {
            computer.ask_with("session.start_attached", params.clone(), staged)
        })
    };

    // Refused, it leaves the file to go with another try.
    computer.start = Start::Refuse;
    let (done, _) = start(&computer, &staged);
    assert_eq!(done.unwrap_err().code, api::ErrorCode::BadRequest);

    // The daemon may have the start and its file, whose answer was lost.
    computer.start = Start::Lose;
    let (done, asked) = start(&computer, &staged);
    assert_eq!(done.unwrap_err().code, api::ErrorCode::OutcomeUnknown);
    assert!(
        !asked.iter().any(|request| matches!(
            request,
            ClientRequest::Agent {
                operation: Operation::Submit(_),
                ..
            }
        )),
        "never started without its files: {asked:?}"
    );
    let attached = computer.attached.lock().unwrap().clone();
    let [_, lost] = &attached[..] else {
        panic!("{attached:?}");
    };
    assert_eq!(lost.request.prompt, "Fix the login page");
    let [image, file] = &lost.attachments[..] else {
        panic!("{lost:?}");
    };
    assert!(image.reference.is_some());
    assert_eq!(
        *file,
        cagents::chat::Attachment::file("/fixture/uploads/build.log")
    );

    // It hadn't started: the phone is asked for the file, and nothing starts
    // without it.
    let (done, _) = start(&computer, &staged);
    assert_eq!(done.unwrap_err().code, api::ErrorCode::NotFound);
    assert_eq!(computer.attached.lock().unwrap().len(), 2);

    // It had: the repeat answers with its agent.
    computer.start = Start::Accept;
    computer.submitted = Some(Submitted {
        request: lost.request.clone(),
        accepted: accepted(lost.request.clone()),
    });
    let (done, asked) = start(&computer, &staged);
    assert!(matches!(done, Ok(Done::Started { .. })), "{done:?}");
    assert!(only_reads(&asked), "{asked:?}");
    assert_eq!(computer.attached.lock().unwrap().len(), 2);
}

#[test]
fn a_first_message_with_nothing_or_too_much_attached_is_refused_unasked() {
    let mut computer = Computer::new();
    let repository = computer.checkout.repository.clone();
    let channel = computer.channel(&repository, None, false);
    let image = super::super::details::fixture_image("screen.png");
    let with = |key: &str, value: serde_json::Value| {
        let mut params = attached_params(channel);
        params["images"] = json!([image]);
        params[key] = value;
        params
    };
    for params in [
        attached_params(channel),
        with("images", json!(vec![&image; api::MAX_UPLOAD_IMAGES + 1])),
        with(
            "files",
            json!(vec![
                uuid::Uuid::new_v4().to_string();
                api::MAX_UPLOAD_FILES + 1
            ]),
        ),
        with("prompt", json!(" ")),
        with("prompt", json!("a".repeat(api::MAX_IMAGE_TEXT_BYTES + 1))),
        with(
            "images",
            json!([{"name": "a".repeat(api::MAX_IMAGE_NAME_BYTES + 1), "png_base64": ""}]),
        ),
    ] {
        let (code_, asked) = code(computer.ask("session.start_attached", params));
        assert_eq!(code_, api::ErrorCode::BadRequest);
        assert!(asked.is_empty(), "{asked:?}");
    }
    // One that isn't an image is never given to the daemon.
    let (code_, _) = code(computer.ask(
        "session.start_attached",
        with(
            "images",
            json!([{"name": "a.png", "png_base64": "c2NyZWVu"}]),
        ),
    ));
    assert_eq!(code_, api::ErrorCode::BadRequest);
    assert!(computer.attached.lock().unwrap().is_empty());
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
    let mut bridge = Bridge::new(socket, ALL, control, outbox, None);
    let settings = computer.settings.clone();
    bridge.settings = Arc::new(move || Ok(settings.clone()));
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
    // It waits for the daemon, which may still be setting the worktree up.
    assert_eq!(asked, computer.finds_a_worktree());

    // A repeat sent while the first was still being made is refused by
    // Git, and answers with what the first made.
    computer.make_worktree = MakeWorktree::MakeAndRefuse;
    let (done, _) = ask(&computer, "raced");
    assert_eq!(done.unwrap(), Done::Worktree("raced".into()));
}

#[test]
fn a_worktree_git_is_still_filling_is_not_answered_as_made() {
    let mut computer = Computer::new();
    // Git names a new worktree's branch before it writes the files, and
    // writes the index once they are all there.
    std::fs::remove_file(computer.checkout.repository.join("worktrees/feature/index")).unwrap();
    computer.make_worktree = MakeWorktree::Refuse;
    let (code_, asked) = code(computer.ask(
        "worktree.create",
        json!({"project": computer.project_id(), "branch": "feature"}),
    ));
    assert_eq!(code_, api::ErrorCode::BadRequest);
    assert!(
        matches!(
            asked[..],
            [
                ClientRequest::ReadWorkspaceModel,
                ClientRequest::DeviceOperation { .. }
            ]
        ),
        "{asked:?}"
    );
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
    assert!(only_reads(&asked), "{asked:?}");
}

#[test]
fn a_project_whose_repository_was_removed_starts_work_in_its_folder() {
    let mut computer = Computer::new();
    let directory = tempfile::tempdir().unwrap();
    let around = directory.path().canonicalize().unwrap();
    let folder = around.join("notes");
    std::fs::create_dir(&folder).unwrap();
    git(&around, &["init", "--quiet"]);
    computer.model.projects.push(ModelProject {
        repository: folder.clone(),
        name: "notes".into(),
        kind: ProjectKind::Git,
        ordinal: 4,
    });
    let channel = computer.channel(&folder, None, false);
    let (done, asked) = computer.ask("session.start", start_params(channel, "claude"));
    assert!(done.is_ok(), "{done:?}");
    assert!(asked.iter().any(|request| matches!(
        request,
        ClientRequest::Agent {
            operation: Operation::Submit(Submit {
                destination: Destination::New(spec),
                ..
            }),
            ..
        } if spec.target.directory == folder
    )));

    let project = folder.to_string_lossy().into_owned();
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

    // What is left of a Git directory is nowhere to work.
    for name in ["objects", "refs"] {
        std::fs::create_dir(folder.join(name)).unwrap();
    }
    let (code_, asked) = code(computer.ask("session.start", start_params(channel, "claude")));
    assert_eq!(code_, api::ErrorCode::NotFound);
    assert!(only_reads(&asked), "{asked:?}");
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
            .offer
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
        agent_title: None,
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

/// Reading the providers' current models can take most of a minute, so it
/// never keeps the phone from what the computer already knows, or waits for
/// that.
#[test]
fn reads_of_current_models_known_ones_and_commands_do_not_wait_for_each_other() {
    use super::super::{
        Bridge, MAX_COMMANDS_READS, MAX_FRESH_READS, MAX_OPTIONS_READS, Outbox, Outgoing,
    };
    let computer = Computer::new();
    let (bridge_end, daemon_end) = UnixStream::pair().unwrap();
    let main = computer.daemon(daemon_end);
    let control = ControlClient::from_stream(bridge_end).unwrap();
    let (outbox, lines) = Outbox::new();
    let root = tempfile::tempdir().unwrap();
    let mut bridge = Bridge::new(root.path().join("daemon"), ALL, control, outbox, None);
    let known = ("work.options", json!({"project": computer.project_id()}));
    let fresh = (
        "work.options",
        json!({"project": computer.project_id(), "fresh": true}),
    );
    let commands = (
        "work.commands",
        json!({"project": computer.project_id(), "provider": "claude"}),
    );
    let refused_as_busy = |bridge: &mut Bridge, (op, params): &(&str, serde_json::Value)| {
        let line = json!({"type": "request", "id": 9, "op": op, "params": params}).to_string();
        assert_eq!(bridge.handle(line.as_bytes()), None);
        // Nothing listens at the socket, so one that isn't busy fails too.
        let Outgoing::Line(line) = lines
            .outgoing
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
        else {
            panic!("expected a line for the phone");
        };
        let api::ServerLine::Error { error, .. } = *line else {
            panic!("expected an error for the phone");
        };
        error.message.contains("The computer is still ")
    };
    for (slots, limit, busy) in [
        (bridge.fresh_slots.clone(), MAX_FRESH_READS, &fresh),
        (bridge.options_slots.clone(), MAX_OPTIONS_READS, &known),
        (bridge.commands_slots.clone(), MAX_COMMANDS_READS, &commands),
    ] {
        // The clone being iterated over is one of them.
        let _held = vec![slots.clone(); limit - 1];
        for asked in [&fresh, &known, &commands] {
            assert_eq!(
                refused_as_busy(&mut bridge, asked),
                std::ptr::eq(asked, busy),
                "{asked:?} beside {busy:?}"
            );
        }
    }
    drop(bridge);
    assert!(main.join().unwrap().is_empty());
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
    let mut bridge = Bridge::new(root.path().join("daemon"), ALL, control, outbox, None);
    let _under_way = bridge.work_slot.clone();
    let line = json!({
        "type": "request",
        "id": 9,
        "op": "work.options",
        "params": {"project": computer.project_id()},
    })
    .to_string();
    assert_eq!(bridge.handle(line.as_bytes()), None);
    let Outgoing::Line(line) = lines
        .outgoing
        .recv_timeout(Duration::from_secs(10))
        .unwrap()
    else {
        panic!("expected a line for the phone");
    };
    let api::ServerLine::Error { id, error } = *line else {
        panic!("expected an error for the phone");
    };
    assert_eq!(id, Some(9));
    assert_eq!(error.code, api::ErrorCode::Unavailable);
    drop(bridge);
    assert!(main.join().unwrap().is_empty());
}

#[test]
fn going_on_with_a_conversation_and_starting_other_work_do_not_wait_for_each_other() {
    use super::super::{Bridge, Outbox, Outgoing};
    let computer = Computer::new();
    let (bridge_end, daemon_end) = UnixStream::pair().unwrap();
    let main = computer.daemon(daemon_end);
    let control = ControlClient::from_stream(bridge_end).unwrap();
    let (outbox, lines) = Outbox::new();
    // Nothing listens here, so one that gets its turn fails for that instead.
    let root = tempfile::tempdir().unwrap();
    let mut bridge = Bridge::new(root.path().join("daemon"), ALL, control, outbox, None);
    let refused_for_its_turn = |bridge: &mut Bridge, op: &str, params: &serde_json::Value| {
        let line = json!({"type": "request", "id": 1, "op": op, "params": params}).to_string();
        assert_eq!(bridge.handle(line.as_bytes()), None);
        let Outgoing::Line(line) = lines
            .outgoing
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
        else {
            panic!("expected a line for the phone");
        };
        let api::ServerLine::Error { error, .. } = *line else {
            panic!("expected an error for the phone");
        };
        error.message.contains("still being")
    };
    let start = start_params(ChannelId::new(), "claude");
    let reopen = json!({"session": TerminalId::new().to_string()});

    let resuming = bridge.resume_slot.clone();
    assert!(refused_for_its_turn(
        &mut bridge,
        "history.resume",
        &history::resume_params()
    ));
    assert!(refused_for_its_turn(&mut bridge, "history.reopen", &reopen));
    assert!(!refused_for_its_turn(&mut bridge, "session.start", &start));
    drop(resuming);

    let _starting = bridge.work_slot.clone();
    assert!(refused_for_its_turn(&mut bridge, "session.start", &start));
    assert!(!refused_for_its_turn(
        &mut bridge,
        "history.reopen",
        &reopen
    ));
    drop(bridge);
    assert!(main.join().unwrap().is_empty());
}

#[test]
fn a_phone_paired_without_start_work_is_refused_before_the_daemon_is_asked() {
    use super::super::{Bridge, Outbox, Outgoing, Scope};
    let computer = Computer::new();
    let (bridge_end, daemon_end) = UnixStream::pair().unwrap();
    let main = computer.daemon(daemon_end);
    let control = ControlClient::from_stream(bridge_end).unwrap();
    let (outbox, lines) = Outbox::new();
    let root = tempfile::tempdir().unwrap();
    let mut bridge = Bridge::new(
        root.path().join("daemon"),
        Scope {
            start_work: false,
            publish: false,
            merge: false,
        },
        control,
        outbox,
        None,
    );
    for (id, op, params) in [
        (1, "work.options", json!({"project": computer.project_id()})),
        (
            2,
            "worktree.create",
            json!({"project": computer.project_id(), "branch": "feature"}),
        ),
        (
            3,
            "channel.create",
            json!({"project": computer.project_id(), "channel": ChannelId::new().to_string()}),
        ),
        (4, "session.start", start_params(ChannelId::new(), "claude")),
        (
            5,
            "run_command",
            json!({"command_id": "c", "revision": 1, "idempotency_key": "k"}),
        ),
        (
            6,
            "history.reopen",
            json!({"session": TerminalId::new().to_string()}),
        ),
        (7, "history.resume", history::resume_params()),
        (8, "accounts.read", json!({})),
        (
            9,
            "limit.change",
            json!({"session": TerminalId::new().to_string(), "change": "start"}),
        ),
    ] {
        let line = json!({"type": "request", "id": id, "op": op, "params": params}).to_string();
        assert_eq!(bridge.handle(line.as_bytes()), None);
        let Outgoing::Line(line) = lines
            .outgoing
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
        else {
            panic!("expected a line for the phone");
        };
        let api::ServerLine::Error { id: told, error } = *line else {
            panic!("expected an error for the phone");
        };
        assert_eq!(told, Some(id), "{op}");
        assert_eq!(error.code, api::ErrorCode::NotAllowed, "{op}");
        assert!(
            error.message.contains("Allow it from the phone menu"),
            "{}",
            error.message
        );
    }
    drop(bridge);
    assert!(main.join().unwrap().is_empty());
}

/// The daemon's Accounts, saying Claude last listed `models`, each with the
/// efforts it takes, and keeps its own login in `home`.
fn claude_accounts(
    registry: &cagents::account::registry::Registry,
    home: &Path,
    models: serde_json::Value,
) -> serde_json::Value {
    json!({
        "installed": {"Claude": true, "Codex": true, "Antigravity": false, "Muse": false, "Omp": false, "OpenCode": false, "Vibe": false},
        "registry": registry,
        "homes": null,
        "system_homes": {"Claude": home},
        "catalogs": {"Claude": {"models": models, "observed_at": 1}},
    })
}

#[test]
fn the_remembered_model_is_offered_only_while_the_provider_lists_it() {
    let mut computer = Computer::new();
    let home = tempfile::tempdir().unwrap();
    let registry = cagents::account::registry::Registry::default();
    let claude = |computer: &Computer| {
        let (done, _) = computer.ask("work.options", json!({"project": computer.project_id()}));
        let Done::Options(options) = done.unwrap() else {
            panic!("options");
        };
        options.providers.into_iter().next().unwrap().offer
    };
    computer.accounts = claude_accounts(
        &registry,
        home.path(),
        json!([{"id": "opus", "label": "Opus", "reasoning": ["low", "high"]}]),
    );
    let offered = claude(&computer);
    assert_eq!(
        (offered.model.as_deref(), offered.reasoning.as_deref()),
        (Some("opus"), Some("high"))
    );
    assert_eq!(offered.model_replaced, None);
    // A model that no longer takes the effort keeps the model alone.
    computer.accounts = claude_accounts(
        &registry,
        home.path(),
        json!([{"id": "opus", "label": "Opus", "reasoning": ["low"]}]),
    );
    let offered = claude(&computer);
    assert_eq!(
        (offered.model.as_deref(), offered.reasoning.as_deref()),
        (Some("opus"), None)
    );
    // One the provider no longer lists leaves both to the provider.
    computer.accounts = claude_accounts(
        &registry,
        home.path(),
        json!([{"id": "sonnet", "label": "Sonnet", "reasoning": []}]),
    );
    let offered = claude(&computer);
    assert_eq!((offered.model, offered.reasoning), (None, None));
    let said = offered.model_replaced.unwrap();
    assert!(said.contains("doesn't list opus"), "{said}");
}

/// The phone offers what the account it would start on lists, not whichever
/// account's list the computer read last.
#[test]
fn options_offer_the_models_of_the_account_a_start_runs_as() {
    let mut computer = Computer::new();
    let home = tempfile::tempdir().unwrap();
    let mut accounts = claude_accounts(
        &cagents::account::registry::Registry::default(),
        home.path(),
        json!([{"id": "sonnet", "label": "Sonnet", "reasoning": []}]),
    );
    let system = cagents::account::Account::system(cagents::agent::Provider::Claude).id();
    accounts["cache_keys"] = json!(
        [(system, "claude:/system")]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>()
    );
    accounts["account_catalogs"] = json!({"claude:/system": {
        "models": [{"id": "opus", "label": "Opus", "reasoning": ["high"]}],
        "observed_at": 1,
        "probed": true,
    }});
    computer.accounts = accounts;
    let (done, _) = computer.ask("work.options", json!({"project": computer.project_id()}));
    let Done::Options(options) = done.unwrap() else {
        panic!("options");
    };
    assert_eq!(options.providers[0].offer.model.as_deref(), Some("opus"));
}

/// With accounts chosen automatically, a model only the second one lists is
/// offered and started, with that account's efforts, and no account is named.
/// Where the daemon could start it on one without the model, it isn't.
#[test]
fn an_automatic_start_offers_a_model_only_another_account_lists() {
    use cagents::account::{Identity, UsageSnapshot, UsageStatus, observations::Entry};
    let mut computer = Computer::new();
    let repository = computer.checkout.repository.clone();
    let channel = computer.channel(&repository, None, false);
    let own = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let (mut automatic, linked) = two_claude_accounts(own.path(), work.path());
    let signed_in = |email: &str| Identity {
        email: Some(email.into()),
        ..Default::default()
    };
    let owner = signed_in("owner@example.com");
    let key = automatic.registered()[0].key;
    automatic.observe_identity(key, &owner);
    let system = cagents::account::Account::system(Provider::Claude);
    let now = cagents::chat::now_ms().unwrap();
    let accounts_as = |registry: &cagents::account::registry::Registry,
                       own_listed_at: u64,
                       status: UsageStatus,
                       identity: Option<Identity>| {
        let list = |models: serde_json::Value, at: u64| json!({"models": models, "observed_at": at, "probed": true});
        let mut accounts = claude_accounts(registry, own.path(), json!([]));
        accounts["cache_keys"] = json!(
            [(system.id(), "own"), (linked.clone(), "work")]
                .into_iter()
                .collect::<std::collections::BTreeMap<_, _>>()
        );
        accounts["entries"] = json!({"work": Entry {
            identity,
            snapshot: UsageSnapshot {
                ordinary_usage_allowed: Some(true),
                ..UsageSnapshot::state(status, "", now)
            },
            inventory_observed_at: None,
        }});
        accounts["account_catalogs"] = json!({
            "own": list(json!([{"id": "opus", "label": "Opus", "reasoning": ["high"]}]), own_listed_at),
            "work": list(json!([
                {"id": "opus", "label": "Opus", "reasoning": ["low"]},
                {"id": "fable", "label": "Fable", "reasoning": ["low"]},
            ]), now),
        });
        accounts
    };
    let accounts = |registry: &cagents::account::registry::Registry,
                    own_listed_at: u64,
                    status: UsageStatus| {
        accounts_as(registry, own_listed_at, status, Some(owner.clone()))
    };
    let offered = |computer: &Computer| {
        let (done, _) = computer.ask("work.options", json!({"project": computer.project_id()}));
        let Done::Options(options) = done.unwrap() else {
            panic!("options");
        };
        options.providers[0]
            .offer
            .models
            .iter()
            .map(|model| (model.id.clone(), model.reasoning.join(",")))
            .collect::<Vec<_>>()
    };
    let start = |computer: &Computer, reasoning: &str| {
        let mut params = start_params(channel, "claude");
        params["model"] = json!("fable");
        params["reasoning"] = json!(reasoning);
        computer.ask("session.start", params)
    };
    let opus = ("opus".to_owned(), "high".to_owned());

    computer.accounts = accounts(&automatic, now, UsageStatus::Ok);
    assert_eq!(
        offered(&computer),
        [opus.clone(), ("fable".into(), "low".into())]
    );
    assert_eq!(code(start(&computer, "high")).0, api::ErrorCode::BadRequest);
    let (done, asked) = start(&computer, "low");
    assert!(done.is_ok());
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
    assert_eq!(
        (spec.model.as_deref(), spec.account.as_ref()),
        (Some("fable"), None)
    );

    // Too old a list doesn't tell the daemon to pass its account over.
    computer.accounts = accounts(&automatic, 1, UsageStatus::Ok);
    assert_eq!(offered(&computer), [opus.clone()]);
    // Nor does it start work on another account without knowing its usage.
    computer.accounts = accounts(&automatic, now, UsageStatus::Unavailable);
    assert_eq!(offered(&computer), [opus.clone()]);
    // Nor where nobody, or another login than its own, is signed in there.
    for identity in [None, Some(signed_in("someone.else@example.com"))] {
        computer.accounts = accounts_as(&automatic, now, UsageStatus::Ok, identity);
        assert_eq!(offered(&computer), [opus.clone()]);
    }
    // Nor does work leave the person's default for a model.
    let mut chosen = automatic.clone();
    chosen.set_default(&system);
    computer.accounts = accounts(&chosen, now, UsageStatus::Ok);
    assert_eq!(offered(&computer), [opus]);
    assert_eq!(code(start(&computer, "low")).0, api::ErrorCode::BadRequest);
}

/// The phone's new chat offers what the desktop's does: the provider's
/// commands in its order, without those the desktop keeps for itself, and the
/// skills on disk before those only the provider listed.
#[test]
fn a_new_chat_s_commands_are_those_the_desktop_offers() {
    let mut computer = Computer::new();
    let skill = |name: &str, description: &str| json!({"name": name, "description": description, "invocation": format!("/{name}")});
    computer.commands = serde_json::from_value(json!({
        "commands": [
            {"name": "goal", "description": "Set a goal"},
            {"name": "Resume", "description": "The provider's own"},
            {"name": "permissions", "description": "The provider's own"},
            {"name": "context", "description": "Show current context usage"},
        ],
        "skills": [
            skill("release", "As it was listed"),
            skill("figma:implement", "From a plugin"),
        ],
        "here": true,
    }))
    .unwrap();
    computer.skills = Some(vec![
        serde_json::from_value(skill("release", "As it is on disk")).unwrap(),
    ]);
    let commands = |computer: &Computer, mut params: serde_json::Value| {
        params["project"] = computer.project_id().into();
        params["provider"] = "claude".into();
        let (done, asked) = computer.ask("work.commands", params);
        let Done::Commands(catalog) = done.unwrap() else {
            panic!("commands");
        };
        let place = computer.commands_asked.lock().unwrap().pop().unwrap();
        (catalog, place, asked)
    };
    let (catalog, place, asked) = commands(&computer, json!({}));
    assert_eq!(
        serde_json::to_value(&catalog).unwrap(),
        json!({
            "commands": [
                {"name": "goal", "description": "Set a goal"},
                {"name": "context", "description": "Show current context usage"},
            ],
            "skills": [
                skill("release", "As it is on disk"),
                skill("figma:implement", "From a plugin"),
            ],
        })
    );
    assert_eq!(place.provider, Provider::Claude);
    assert_eq!(place.account, Path::new("/home/person/.claude"));
    assert_eq!(place.folder, computer.checkout.main);
    // The skills are looked for with the same launch.
    let Some(ClientRequest::DeviceOperation {
        operation: device_service::Operation::Skills { launch },
    }) = asked.last()
    else {
        panic!("{asked:?}");
    };
    assert_eq!(draft_commands::Place::of(launch), Some(place));

    // In a worktree, for the project's account, and for the one chosen.
    let own = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let (registry, linked) = two_claude_accounts(own.path(), work.path());
    computer.accounts = claude_accounts(&registry, own.path(), json!([]));
    let (_, place, _) = commands(&computer, json!({"worktree": "feature"}));
    assert_eq!(place.account, own.path());
    assert_eq!(
        translate::worktree_name(&computer.checkout.repository, &place.folder),
        "feature"
    );
    let (_, place, _) = commands(&computer, json!({"account": linked.to_string()}));
    assert_eq!(place.account, work.path());

    // Skills that can't be read cost only those on disk.
    computer.skills = None;
    let (catalog, _, _) = commands(&computer, json!({}));
    assert_eq!(catalog.commands.len(), 2);
    assert_eq!(catalog.skills.len(), 2);
}

#[test]
fn commands_are_offered_only_where_a_new_chat_can_start() {
    let mut computer = Computer::new();
    computer.settings.set_uses_provider(Provider::Codex, false);
    let project = computer.project_id();
    for (params, refused) in [
        (
            json!({"project": CLOSED, "provider": "claude"}),
            api::ErrorCode::NotFound,
        ),
        (
            json!({"project": project, "provider": "claude", "worktree": "../elsewhere"}),
            api::ErrorCode::NotFound,
        ),
        (
            json!({"project": project, "provider": "codex"}),
            api::ErrorCode::BadRequest,
        ),
        (
            json!({"project": project, "provider": "claude", "account": "claude/gone"}),
            api::ErrorCode::BadRequest,
        ),
    ] {
        let (code, asked) = code(computer.ask("work.commands", params));
        assert_eq!(code, refused);
        assert!(only_reads(&asked), "{asked:?}");
    }
    assert!(computer.commands_asked.lock().unwrap().is_empty());
}

/// Asked for the current models, the computer reads those of every account the
/// person can choose, not only the one a start would run as, and offers what
/// they list now. Asked again without, or by a daemon that can't read them, it
/// offers what it last knew.
#[test]
fn fresh_options_read_the_accounts_models_first() {
    let mut computer = Computer::new();
    let own = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let (mut registry, linked) = two_claude_accounts(own.path(), work.path());
    let system = cagents::account::Account::system(Provider::Claude);
    registry.set_project_default(&computer.checkout.repository, &system);
    computer.accounts = claude_accounts(
        &registry,
        own.path(),
        json!([{"id": "sonnet", "label": "Sonnet", "reasoning": []}]),
    );
    computer.accounts["installed"]["Omp"] = true.into();
    // The model it starts on, and those of the account it doesn't start on
    // where they are its own.
    let choices = |computer: &Computer, params| {
        let (done, _) = computer.ask("work.options", params);
        let Done::Options(options) = done.unwrap() else {
            panic!("options");
        };
        let claude = &options.providers[0];
        assert_eq!(claude.accounts.len(), 2, "{:?}", claude.accounts);
        let other = offered_account(claude, &linked);
        let listed = other.offer.as_ref().map_or_else(Vec::new, |offer| {
            offer.models.iter().map(|model| model.id.clone()).collect()
        });
        (claude.offer.model.clone(), listed)
    };
    let known = (None, Vec::new());
    let project = computer.project_id();
    let fresh = json!({"project": project, "fresh": true});
    assert_eq!(choices(&computer, fresh.clone()), known);
    let mut readable = [
        system.id(),
        linked.clone(),
        cagents::account::Account::system(Provider::Codex).id(),
        cagents::account::Account::system(Provider::Omp).id(),
    ];
    readable.sort();
    assert_eq!(*computer.models_asked.lock().unwrap(), readable);
    let lists = |id: &str| {
        serde_json::from_value(json!({
            "models": [{"id": id, "label": id, "reasoning": ["high"]}],
            "observed_at": 2,
            "probed": true,
        }))
        .unwrap()
    };
    computer.models = [
        (system.id(), lists("opus")),
        (linked.clone(), lists("haiku")),
    ]
    .into();
    assert_eq!(
        choices(&computer, fresh.clone()),
        (Some("opus".into()), vec!["haiku".into()])
    );
    // An account it couldn't read takes the provider's latest list, as a
    // start does, and not the one from before the others were read.
    computer.models.remove(&system.id());
    computer.accounts_renewed = Some(claude_accounts(
        &registry,
        own.path(),
        json!([{"id": "opus", "label": "Opus", "reasoning": ["high"]}]),
    ));
    assert_eq!(
        choices(&computer, fresh),
        (Some("opus".into()), vec!["haiku".into()])
    );
    computer.models_asked.lock().unwrap().clear();
    assert_eq!(choices(&computer, json!({"project": project})), known);
    assert!(computer.models_asked.lock().unwrap().is_empty());
}

#[test]
fn a_start_takes_only_a_model_and_effort_the_provider_lists() {
    let mut computer = Computer::new();
    let home = tempfile::tempdir().unwrap();
    computer.accounts = claude_accounts(
        &cagents::account::registry::Registry::default(),
        home.path(),
        json!([{"id": "opus", "label": "Opus", "reasoning": ["low", "high"]}]),
    );
    let repository = computer.checkout.repository.clone();
    let channel = computer.channel(&repository, None, false);
    let start = |model: Option<&str>, reasoning: Option<&str>| {
        let mut params = start_params(channel, "claude");
        params["model"] = json!(model);
        params["reasoning"] = json!(reasoning);
        computer.ask("session.start", params)
    };
    for (model, reasoning) in [
        (Some("sonnet"), None),
        (Some("opus"), Some("max")),
        (Some(" opus"), None),
        (Some("opus"), Some("high; rm")),
    ] {
        let (code_, asked) = code(start(model, reasoning));
        assert_eq!(code_, api::ErrorCode::BadRequest, "{model:?} {reasoning:?}");
        assert!(only_reads(&asked), "{asked:?}");
    }
    let (done, asked) = start(Some("opus"), Some("low"));
    assert!(done.is_ok());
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
    assert_eq!(
        (spec.model.as_deref(), spec.reasoning_effort.as_deref()),
        (Some("opus"), Some("low"))
    );
}

#[test]
fn without_the_providers_list_a_start_takes_only_the_model_the_desktop_would() {
    // The computer remembers Opus for Claude, which hasn't listed its models.
    let mut computer = Computer::new();
    let repository = computer.checkout.repository.clone();
    let channel = computer.channel(&repository, None, false);
    let start = |model: &str| {
        let mut params = start_params(channel, "claude");
        params["model"] = json!(model);
        computer.ask("session.start", params)
    };
    for model in ["sonnet", "--dangerously-skip-permissions", "-m"] {
        let (code_, asked) = code(start(model));
        assert_eq!(code_, api::ErrorCode::BadRequest, "{model}");
        assert!(only_reads(&asked), "{asked:?}");
    }
    let (done, _) = start("opus");
    assert!(done.is_ok());
    // Nor an effort the desktop wouldn't start it on.
    let effort = |reasoning: &str| {
        let mut params = start_params(channel, "claude");
        params["model"] = json!("opus");
        params["reasoning"] = json!(reasoning);
        computer.ask("session.start", params)
    };
    let (code_, asked) = code(effort("low"));
    assert_eq!(code_, api::ErrorCode::BadRequest);
    assert!(only_reads(&asked), "{asked:?}");
    assert!(effort("high").0.is_ok());
}

#[test]
fn a_start_runs_on_the_account_the_desktop_would_and_reads_its_policy() {
    use cagents::account::{Account, registry::Registry};
    let mut computer = Computer::new();
    let repository = computer.checkout.repository.clone();
    let channel = computer.channel(&repository, None, false);
    // Claude's own login forbids bypassing permissions.
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("settings.json"),
        r#"{"permissions":{"disableBypassPermissionsMode":"disable"}}"#,
    )
    .unwrap();
    let started = |computer: &Computer| {
        let (done, asked) = computer.ask("session.start", start_params(channel, "claude"));
        done.unwrap();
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
        spec.account.clone()
    };
    let bypass = |computer: &Computer| {
        let (done, _) = computer.ask("work.options", json!({"project": computer.project_id()}));
        let Done::Options(options) = done.unwrap() else {
            panic!("options");
        };
        options.providers[0]
            .offer
            .permission_modes
            .iter()
            .any(|mode| mode.id == "bypassPermissions")
    };
    let mut bypassing = start_params(channel, "claude");
    bypassing["permission_mode"] = json!("bypassPermissions");

    // The daemon picks the account when the agent launches; every account it
    // may pick has its policy read.
    let mut registry = Registry::default();
    computer.accounts = claude_accounts(&registry, home.path(), json!([]));
    assert_eq!(started(&computer), None);
    assert!(!bypass(&computer));
    let (code_, _) = code(computer.ask("session.start", bypassing.clone()));
    assert_eq!(code_, api::ErrorCode::NotAllowed);

    // The account the person chose for the project is named.
    let system = Account::system(Provider::Claude);
    registry.set_project_default(&repository, &system);
    computer.accounts = claude_accounts(&registry, home.path(), json!([]));
    assert_eq!(started(&computer), Some(system.id()));
    assert!(!bypass(&computer));
    let (code_, _) = code(computer.ask("session.start", bypassing.clone()));
    assert_eq!(code_, api::ErrorCode::NotAllowed);

    // The default for every project is where work starts, and leaves once it
    // runs out, so naming it would hold the agent there.
    let mut registry = Registry::default();
    registry.set_default(&system);
    computer.accounts = claude_accounts(&registry, home.path(), json!([]));
    assert_eq!(started(&computer), None);

    // With no policy in that account's home, it may bypass.
    std::fs::remove_file(home.path().join("settings.json")).unwrap();
    assert!(bypass(&computer));
    let (done, _) = computer.ask("session.start", bypassing);
    assert!(done.is_ok());
}

#[test]
fn one_change_at_a_time_across_every_bridge() {
    let computer = Computer::new();
    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("daemon");
    let held = ChangeLock::take(&socket).unwrap();
    let refused = ChangeLock::take(&socket).err().expect("held elsewhere");
    assert_eq!(refused.code, api::ErrorCode::Unavailable);
    drop(held);
    assert!(ChangeLock::take(&socket).is_ok());

    // Through the bridge: reading the options doesn't wait for a change.
    use super::super::{Bridge, Outbox, Outgoing};
    let _held = ChangeLock::take(&socket).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let (bridge_end, daemon_end) = UnixStream::pair().unwrap();
    let main = computer.daemon(daemon_end);
    let control = ControlClient::from_stream(bridge_end).unwrap();
    let (outbox, lines) = Outbox::new();
    let mut bridge = Bridge::new(socket, ALL, control, outbox, None);
    let mut answer = |id: u64, op: &str, params: serde_json::Value| {
        let line = json!({"type": "request", "id": id, "op": op, "params": params}).to_string();
        assert_eq!(bridge.handle(line.as_bytes()), None);
        let (stream, _) = listener.accept().unwrap();
        let asked = computer.daemon(stream).join().unwrap();
        let Outgoing::Line(told) = lines
            .outgoing
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
        else {
            panic!("expected a line for the phone");
        };
        (*told, asked)
    };
    let (told, _) = answer(1, "work.options", json!({"project": computer.project_id()}));
    assert!(
        matches!(told, api::ServerLine::Ok { id: 1, .. }),
        "{told:?}"
    );
    let (told, asked) = answer(
        2,
        "channel.create",
        json!({"project": computer.project_id(), "channel": ChannelId::new().to_string()}),
    );
    let api::ServerLine::Error { id, error } = told else {
        panic!("{told:?}");
    };
    assert_eq!((id, error.code), (Some(2), api::ErrorCode::Unavailable));
    assert!(
        error.message.contains("on this computer"),
        "{}",
        error.message
    );

    // Nor does going on with a conversation, which the daemon guards itself.
    let (told, _) = answer(
        3,
        "history.reopen",
        json!({"session": TerminalId::new().to_string()}),
    );
    let api::ServerLine::Error { error, .. } = told else {
        panic!("{told:?}");
    };
    assert_eq!(error.code, api::ErrorCode::NotFound, "{}", error.message);
    assert!(asked.is_empty(), "{asked:?}");
    drop(bridge);
    assert!(main.join().unwrap().is_empty());
}

/// Two Claude accounts: the CLI's own login in `own`, and one the person
/// linked in `other`, whose ID is returned.
fn two_claude_accounts(
    own: &Path,
    other: &Path,
) -> (
    cagents::account::registry::Registry,
    cagents::account::AccountId,
) {
    let mut registry = cagents::account::registry::Registry::default();
    let key = uuid::Uuid::new_v4();
    registry
        .link(
            Provider::Claude,
            key,
            other.to_path_buf(),
            Some(own),
            None,
            1,
        )
        .unwrap();
    let id = cagents::account::Account::linked(Provider::Claude, key, other.to_path_buf()).id();
    (registry, id)
}

/// The account `id` among those `provider` offers.
fn offered_account<'a>(
    provider: &'a api::StartProvider,
    id: &cagents::account::AccountId,
) -> &'a api::StartAccount {
    provider
        .accounts
        .iter()
        .find(|account| account.id == id.to_string())
        .unwrap_or_else(|| panic!("{id} in {:?}", provider.accounts))
}

/// A start that names no model runs the one the project's settings name, or
/// else its account's.
#[test]
fn the_default_model_is_the_one_claudes_settings_name() {
    let mut computer = Computer::new();
    let own = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let (mut registry, linked) = two_claude_accounts(own.path(), work.path());
    let system = cagents::account::Account::system(Provider::Claude);
    registry.set_project_default(&computer.checkout.repository, &system);
    computer.accounts = claude_accounts(
        &registry,
        own.path(),
        json!([
            {"id": "default", "label": "Default (Opus)", "reasoning": []},
            {"id": "opus", "label": "Opus", "reasoning": []},
            {"id": "haiku", "label": "Haiku", "reasoning": []},
        ]),
    );
    let defaults = |computer: &Computer| {
        let (done, _) = computer.ask("work.options", json!({"project": computer.project_id()}));
        let Done::Options(options) = done.unwrap() else {
            panic!("options");
        };
        let claude = options.providers.into_iter().next().unwrap();
        let other = offered_account(&claude, &linked).offer.clone();
        (
            claude.offer.default_model,
            other.map(|offer| offer.default_model),
        )
    };
    let name = |path: &Path, model: &str| {
        std::fs::write(path, json!({"env": {"ANTHROPIC_MODEL": model}}).to_string()).unwrap();
    };
    name(&own.path().join("settings.json"), "haiku");
    name(&work.path().join("settings.json"), "opus");
    assert_eq!(
        defaults(&computer),
        (Some("haiku".into()), Some(Some("opus".into()))),
        "each account's own settings"
    );
    // One the list doesn't have isn't passed off as the provider's default.
    name(&own.path().join("settings.json"), "opusplan");
    assert_eq!(defaults(&computer).0, None);
    let project = computer.checkout.main.join(".claude");
    std::fs::create_dir_all(&project).unwrap();
    name(&project.join("settings.json"), "haiku");
    assert_eq!(
        defaults(&computer),
        (Some("haiku".into()), None),
        "the project's settings outrank both accounts'"
    );
}

#[test]
fn a_provider_with_two_accounts_offers_each_with_its_own_models_and_policy() {
    let mut computer = Computer::new();
    let own = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    std::fs::write(
        work.path().join("settings.json"),
        r#"{"permissions":{"disableBypassPermissionsMode":"disable"}}"#,
    )
    .unwrap();
    let (mut registry, linked) = two_claude_accounts(own.path(), work.path());
    let system = cagents::account::Account::system(Provider::Claude);
    registry.set_label(&system, Some("Personal".into()));
    registry.set_project_default(&computer.checkout.repository, &system);
    let mut accounts = claude_accounts(
        &registry,
        own.path(),
        json!([
            {"id": "default", "label": "Default (Opus)", "reasoning": ["low", "high"]},
            {"id": "opus", "label": "Opus", "reasoning": ["low", "high"]},
        ]),
    );
    accounts["catalogs"]["Claude"]["reasoning_defaults"] = json!({"opus": "high"});
    accounts["cache_keys"] = json!(std::collections::BTreeMap::from([(
        &linked,
        "claude:/work"
    )]));
    accounts["account_catalogs"] = json!({"claude:/work": {
        "models": [{"id": "sonnet", "label": "Sonnet", "reasoning": []}],
        "observed_at": 1,
        "probed": true,
    }});
    computer.accounts = accounts.clone();
    let claude = |computer: &Computer| {
        let (done, _) = computer.ask("work.options", json!({"project": computer.project_id()}));
        let Done::Options(options) = done.unwrap() else {
            panic!("options");
        };
        // A provider with one account has none to choose between.
        assert!(options.providers[1].accounts.is_empty());
        assert_eq!(options.providers[1].default_account, None);
        assert_eq!(options.providers[1].preferred_account, None);
        options.providers.into_iter().next().unwrap()
    };
    let offered = claude(&computer);
    let models = |offer: &api::StartOffer| -> Vec<String> {
        offer.models.iter().map(|model| model.id.clone()).collect()
    };
    let bypasses = |offer: &api::StartOffer| {
        offer
            .permission_modes
            .iter()
            .any(|mode| mode.id == "bypassPermissions")
    };
    assert_eq!(models(&offered.offer), ["default", "opus"]);
    assert_eq!(offered.offer.default_model.as_deref(), Some("default"));
    assert_eq!(
        offered.offer.models[1].default_reasoning.as_deref(),
        Some("high")
    );
    assert!(bypasses(&offered.offer));
    assert_eq!(offered.default_account, Some(system.id().to_string()));
    assert_eq!(offered.preferred_account, None);
    // By name: "Claude Code · …", then "Personal".
    let [other, personal] = offered.accounts.as_slice() else {
        panic!("{:?}", offered.accounts);
    };
    // The account it would start on offers what the provider says already.
    assert_eq!(
        (personal.label.as_str(), &personal.offer),
        ("Personal", &None)
    );
    assert_eq!(other.id, linked.to_string());
    let own_offer = other.offer.as_ref().unwrap();
    assert_eq!(models(own_offer), ["sonnet"]);
    assert_eq!((&own_offer.model, &own_offer.default_model), (&None, &None));
    assert!(!bypasses(own_offer));

    // The default for every project is where it starts, not where it stays,
    // so it starts only in a mode the account it may go on to allows too.
    let (mut switching, _) = two_claude_accounts(own.path(), work.path());
    switching.set_default(&system);
    accounts["registry"] = json!(switching);
    computer.accounts = accounts.clone();
    let offered = claude(&computer);
    assert_eq!(offered.default_account, None);
    assert_eq!(offered.preferred_account, Some(system.id().to_string()));
    assert!(!bypasses(&offered.offer));
    assert!(bypasses(
        offered_account(&offered, &system.id())
            .offer
            .as_ref()
            .unwrap()
    ));

    // With no default, the computer compares the accounts.
    switching.set_automatic(Provider::Claude);
    accounts["registry"] = json!(switching);
    computer.accounts = accounts.clone();
    let offered = claude(&computer);
    assert_eq!(offered.accounts.len(), 2);
    assert_eq!(offered.default_account, None);
    assert_eq!(offered.preferred_account, None);

    // One whose folder is gone isn't offered, unless the project is set to it.
    work.close().unwrap();
    assert!(claude(&computer).accounts.is_empty());
    let settled = registry
        .accounts(None)
        .into_iter()
        .find(|account| account.id() == linked);
    registry.set_project_default(&computer.checkout.repository, &settled.unwrap());
    accounts["registry"] = json!(registry);
    computer.accounts = accounts;
    let offered = claude(&computer);
    assert_eq!(offered.accounts.len(), 2);
    assert_eq!(offered.default_account, Some(linked.to_string()));
    assert_eq!(offered.preferred_account, None);
}

#[test]
fn a_start_runs_on_the_account_the_phone_named_and_reads_its_policy_and_models() {
    let mut computer = Computer::new();
    let repository = computer.checkout.repository.clone();
    let channel = computer.channel(&repository, None, false);
    let own = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    std::fs::write(
        work.path().join("settings.json"),
        r#"{"permissions":{"disableBypassPermissionsMode":"disable"}}"#,
    )
    .unwrap();
    let (registry, linked) = two_claude_accounts(own.path(), work.path());
    let mut accounts = claude_accounts(
        &registry,
        own.path(),
        json!([{"id": "opus", "label": "Opus", "reasoning": []}]),
    );
    accounts["cache_keys"] = json!(std::collections::BTreeMap::from([(
        &linked,
        "claude:/work"
    )]));
    accounts["account_catalogs"] = json!({"claude:/work": {
        "models": [{"id": "sonnet", "label": "Sonnet", "reasoning": []}],
        "observed_at": 1,
        "probed": true,
    }});
    computer.accounts = accounts;
    let system = cagents::account::Account::system(Provider::Claude).id();
    let start = |account: &str, choice: serde_json::Value| {
        let mut params = start_params(channel, "claude");
        params["account"] = json!(account);
        for (key, value) in choice.as_object().unwrap() {
            params[key] = value.clone();
        }
        computer.ask("session.start", params)
    };

    let (done, asked) = start(linked.as_str(), json!({"model": "sonnet"}));
    done.unwrap();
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
    assert_eq!(spec.account.as_ref(), Some(&linked));

    // Another account's model, and a mode this one's policy forbids.
    let bypass = json!({"permission_mode": "bypassPermissions"});
    let (refused, _) = code(start(linked.as_str(), json!({"model": "opus"})));
    assert_eq!(refused, api::ErrorCode::BadRequest);
    let (refused, _) = code(start(linked.as_str(), bypass.clone()));
    assert_eq!(refused, api::ErrorCode::NotAllowed);
    assert!(start(system.as_str(), bypass).0.is_ok());

    // An account removed since, or another provider's, starts nothing.
    for missing in [
        "claude/6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a44",
        "codex/system",
    ] {
        let (refused, asked) = code(start(missing, json!({})));
        assert_eq!(refused, api::ErrorCode::BadRequest);
        assert!(only_reads(&asked));
    }
}

#[test]
fn work_options_marks_dated_models_that_repeat_an_alias() {
    let mut computer = Computer::new();
    computer.accounts = json!({
        "installed": {"Claude": false, "Codex": false, "Antigravity": false, "Muse": false, "Omp": true, "OpenCode": false, "Vibe": false},
        "registry": cagents::account::registry::Registry::default(),
        "homes": null,
        "catalogs": {
            "Omp": {
                "models": [
                    {"id": "anthropic/claude-opus-4-5", "label": "Claude Opus 4.5", "reasoning": ["low", "high"]},
                    {"id": "anthropic/claude-opus-4-5-20251101", "label": "Claude Opus 4.5", "reasoning": ["low", "high"]},
                    {"id": "anthropic/claude-sonnet-4-0", "label": "Claude Sonnet 4", "reasoning": []},
                    {"id": "anthropic/claude-sonnet-4-20250514", "label": "Claude Sonnet 4", "reasoning": []},
                    {"id": "anthropic/claude-3-opus-20240229", "label": "Claude Opus 3", "reasoning": []},
                ],
                "observed_at": 1,
                "probed": true,
            }
        }
    });
    let (done, _) = computer.ask("work.options", json!({"project": computer.project_id()}));
    let Done::Options(options) = done.unwrap() else {
        panic!("options");
    };
    let omp = options
        .providers
        .iter()
        .find(|provider| provider.id == "omp")
        .expect("Oh My Pi provider");
    let repeats: Vec<_> = omp
        .offer
        .models
        .iter()
        .map(|model| (model.id.as_str(), model.repeats.as_deref()))
        .collect();
    assert_eq!(
        repeats,
        [
            ("anthropic/claude-opus-4-5", None),
            (
                "anthropic/claude-opus-4-5-20251101",
                Some("anthropic/claude-opus-4-5")
            ),
            ("anthropic/claude-sonnet-4-0", None),
            (
                "anthropic/claude-sonnet-4-20250514",
                Some("anthropic/claude-sonnet-4-0")
            ),
            ("anthropic/claude-3-opus-20240229", None),
        ]
    );
}
