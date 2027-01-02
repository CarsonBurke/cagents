//! Holds the mobile API to its promise that, within a version, it only grows.
//!
//! `crates/mobile-api/fixtures/v1.jsonl` records one message of every shape
//! the API has had. Each recorded message must still decode, and encoding
//! what it decodes to must say at least everything it said: a removed or
//! renamed field, a renamed enum value or a changed tag fails here. The phone
//! app's own tests can read the same file.
//!
//! A new shape fails [`every_example_is_recorded`] until it is recorded:
//! `CAGENTS_RECORD_MOBILE_API=1` appends examples that have no recording.
//! Recordings are never rewritten.

// Nothing here depends on a feature, so only the cli lane runs this target.
#![cfg(not(any(feature = "host", feature = "ui")))]

use std::{collections::BTreeMap, path::PathBuf};

use cagents_mobile_api::*;
use serde_json::{Value, json};

const READ_CHECKPOINT: &str = "1d79da8a-cd02-454c-a74e-411012875f33";
const RECORD: &str = "CAGENTS_RECORD_MOBILE_API";

fn recordings_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("crates/mobile-api/fixtures/v1.jsonl")
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Direction {
    Client,
    Server,
}

impl Direction {
    fn name(self) -> &'static str {
        match self {
            Self::Client => "client",
            Self::Server => "server",
        }
    }

    /// Decode `message` as this direction's line and encode it again.
    fn round_trip(self, message: &Value) -> Result<Value, serde_json::Error> {
        match self {
            Self::Client => {
                serde_json::from_value::<ClientLine>(message.clone()).map(|line| json!(line))
            }
            Self::Server => {
                serde_json::from_value::<ServerLine>(message.clone()).map(|line| json!(line))
            }
        }
    }
}

fn request(id: u64, call: Call) -> (Direction, Value) {
    (
        Direction::Client,
        json!(ClientLine::Request(Request { id, call })),
    )
}

fn server(line: ServerLine) -> (Direction, Value) {
    (Direction::Server, json!(line))
}

fn event(event: Event) -> (Direction, Value) {
    server(ServerLine::Event(event))
}

fn work_range() -> String {
    format!("{}..{}", "a".repeat(40), "b".repeat(40))
}

fn choice(id: &str) -> Choice {
    Choice {
        id: id.into(),
        label: id.into(),
        description: String::new(),
        note: false,
    }
}

fn state() -> ConversationState {
    ConversationState {
        title: Some("Fix the build".into()),
        activity: Activity::Waiting,
        busy: true,
        ready: true,
        can_attach_image: true,
        exited: false,
        error: Some("Usage limit reached".into()),
        read_only: Some("Saved history".into()),
        has_earlier: true,
        has_later: false,
        loading_earlier: false,
        model: Some("opus".into()),
        requests: vec![PendingRequest {
            id: "r1".into(),
            kind: RequestKind::Approval,
            title: "Run cargo test?".into(),
            description: "cargo test".into(),
            fields: vec![RequestField {
                id: "reason".into(),
                label: "Reason".into(),
                description: String::new(),
                choices: vec![choice("ci")],
                multiple: false,
                secret: false,
                initial: String::new(),
                choices_only: false,
            }],
            actions: vec![choice("allow"), choice("deny")],
            parts: None,
        }],
        queued: vec![QueuedMessage {
            id: "q1".into(),
            text: "Also run clippy".into(),
            files: Vec::new(),
            with_agent: false,
            timing: None,
        }],
        plan: vec![PlanStep {
            text: "Reproduce".into(),
            status: PlanStatus::Active,
        }],
        subagents: vec![Subagent {
            id: "t1".into(),
            kind: "Explore".into(),
            description: "Map the code".into(),
            status: ToolStatus::Running,
            waiting: false,
        }],
        controls: None,
        send_now: None,
        reasoning: None,
        permission_mode: None,
        fast_mode: None,
        finished: None,
        last_active: None,
        background: None,
        standing: None,
    }
}

fn item(id: &str, role: Role, body: ItemBody) -> Item {
    Item {
        id: id.into(),
        role,
        body,
        started_at: Some(1),
        at: Some(2),
        step: None,
        pictures: Vec::new(),
    }
}

fn step(id: &str, body: ItemBody, title: StepTitle) -> Item {
    Item {
        step: Some(title),
        ..item(id, Role::Assistant, body)
    }
}

fn titled(verb: &str, label: &str, path: bool, tally: StepTally, count: u64) -> StepTitle {
    StepTitle {
        verb: verb.into(),
        label: label.into(),
        path,
        tally,
        count,
    }
}

/// One message of every shape, named.
fn examples() -> BTreeMap<&'static str, (Direction, Value)> {
    let session = || "8d4f2a8e-3c55-4b8e-9d2a-1f0c6b7e5a10".to_owned();
    let queued = |message| {
        event(Event::Conversation(Box::new(ConversationUpdate {
            session: session(),
            reset: false,
            read_checkpoint: None,
            state: ConversationState {
                queued: vec![message],
                ..state()
            },
            order: None,
            items: Vec::new(),
            appends: Vec::new(),
            catalog: None,
        })))
    };
    let command = || "57a1eeb8-7745-47d6-ab1a-9adc040f10bb".to_owned();
    let subject = || CommandSubject {
        host: "github.com".into(),
        owner: "example".into(),
        repo: "project".into(),
        kind: CommandSubjectKind::PullRequest,
        number: 42,
    };
    BTreeMap::from([
        (
            "hello",
            (
                Direction::Client,
                json!(ClientLine::Hello(Hello {
                    api_min: 1,
                    api_max: 1,
                    client: ClientInfo {
                        name: "cagents-android".into(),
                        version: "1.0.0".into(),
                    },
                })),
            ),
        ),
        ("ping", request(1, Call::Ping {})),
        ("sessions.watch", request(2, Call::WatchSessions {})),
        ("sessions.unwatch", request(3, Call::UnwatchSessions {})),
        (
            "notifications.watch",
            request(4, Call::WatchNotifications {}),
        ),
        (
            "notifications.unwatch",
            request(5, Call::UnwatchNotifications {}),
        ),
        (
            "notification.acknowledge",
            request(
                6,
                Call::AcknowledgeNotification {
                    id: "0b0e7a52-6f6b-4f7c-8a35-5c9f3f0e2d11".into(),
                },
            ),
        ),
        (
            "conversation.watch",
            request(
                7,
                Call::WatchConversation {
                    session: session(),
                    returning: None,
                },
            ),
        ),
        (
            "conversation.watch returning",
            request(
                7,
                Call::WatchConversation {
                    session: session(),
                    returning: Some(true),
                },
            ),
        ),
        (
            "conversation.unwatch",
            request(8, Call::UnwatchConversation { session: session() }),
        ),
        (
            "terminal.watch",
            request(24, Call::WatchTerminal { session: session() }),
        ),
        (
            "terminal.unwatch",
            request(25, Call::UnwatchTerminal { session: session() }),
        ),
        (
            "conversation.read_checkpoint",
            request(26, Call::RefreshReadCheckpoint { session: session() }),
        ),
        (
            "conversation.read",
            request(
                27,
                Call::ReadConversation {
                    session: session(),
                    checkpoint: READ_CHECKPOINT.into(),
                },
            ),
        ),
        (
            "conversation.load_earlier",
            request(9, Call::LoadEarlier { session: session() }),
        ),
        (
            "conversation.latest",
            request(
                9,
                Call::ShowLatest {
                    session: session(),
                    following: None,
                },
            ),
        ),
        (
            "conversation.latest following",
            request(
                9,
                Call::ShowLatest {
                    session: session(),
                    following: Some(true),
                },
            ),
        ),
        (
            "conversation.send",
            request(
                10,
                Call::Send {
                    session: session(),
                    text: "Run the tests".into(),
                    mode: SendMode::Steer,
                    key: None,
                },
            ),
        ),
        (
            "conversation.remove_queued",
            request(
                30,
                Call::RemoveQueued {
                    session: session(),
                    id: "q1".into(),
                },
            ),
        ),
        (
            "conversation.send_queued_now",
            request(31, Call::SendQueuedNow { session: session() }),
        ),
        (
            "conversation.set_model",
            request(
                32,
                Call::SetModel {
                    session: session(),
                    model: "opus".into(),
                    reasoning: Some("high".into()),
                },
            ),
        ),
        (
            "conversation.set_permission_mode",
            request(
                33,
                Call::SetPermissionMode {
                    session: session(),
                    mode: "plan".into(),
                },
            ),
        ),
        (
            "conversation.set_fast_mode",
            request(
                34,
                Call::SetFastMode {
                    session: session(),
                    enabled: true,
                },
            ),
        ),
        (
            "conversation.compact",
            request(35, Call::Compact { session: session() }),
        ),
        (
            "conversation.output",
            request(
                20,
                Call::ReadOutput {
                    session: session(),
                    item: "c".into(),
                    cursor: None,
                },
            ),
        ),
        (
            "conversation.diff",
            request(
                21,
                Call::ReadDiff {
                    session: session(),
                    item: "edit".into(),
                    path: "src/lib.rs".into(),
                    cursor: Some("next".into()),
                },
            ),
        ),
        (
            "conversation.image",
            request(
                22,
                Call::ReadImage {
                    session: session(),
                    item: "image".into(),
                    picture: None,
                    cursor: None,
                },
            ),
        ),
        (
            "conversation.image picture",
            request(
                97,
                Call::ReadImage {
                    session: session(),
                    item: "answer".into(),
                    picture: Some("3f1c9a7be0d24c58".into()),
                    cursor: None,
                },
            ),
        ),
        (
            "welcome pictures",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.4.0".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                service: None,
                now: None,
                features: vec![Feature::ConversationDetails, Feature::Pictures],
                push: None,
                withheld: Vec::new(),
            })),
        ),
        (
            "event conversation pictures",
            event(Event::Conversation(Box::new(ConversationUpdate {
                session: session(),
                reset: false,
                read_checkpoint: None,
                state: state(),
                catalog: None,
                order: None,
                items: vec![Item {
                    pictures: vec![
                        Picture {
                            id: "3f1c9a7be0d24c58".into(),
                            address: "/tmp/before.png".into(),
                            width: 1080,
                            height: 2400,
                            version: "18a2-5f".into(),
                            changed: true,
                            unavailable: None,
                        },
                        Picture {
                            id: "8be0217dd4a65b19".into(),
                            address: "after.png".into(),
                            unavailable: Some("This picture isn’t on the computer.".into()),
                            ..Picture::default()
                        },
                    ],
                    ..item(
                        "answer",
                        Role::Assistant,
                        ItemBody::Text {
                            text: "| Before | After |\n| --- | --- |\n| ![](/tmp/before.png) | ![](after.png) |".into(),
                            thinking: false,
                            commentary: false,
                        },
                    )
                }],
                appends: Vec::new(),
            }))),
        ),
        (
            "conversation.send_image",
            request(
                23,
                Call::SendImage {
                    session: session(),
                    text: "Look here".into(),
                    name: "image.png".into(),
                    png_base64: "aW1hZ2U=".into(),
                    mode: SendMode::Send,
                    key: None,
                },
            ),
        ),
        (
            "conversation.send_images",
            request(
                61,
                Call::SendImages {
                    session: session(),
                    text: "Which is right?".into(),
                    images: vec![
                        ImageUpload {
                            name: "before.png".into(),
                            png_base64: "YmVmb3Jl".into(),
                        },
                        ImageUpload {
                            name: "after.png".into(),
                            png_base64: "YWZ0ZXI=".into(),
                        },
                    ],
                    mode: SendMode::Queue,
                    key: None,
                },
            ),
        ),
        (
            "welcome multiple images",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.3.3".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                service: None,
                now: None,
                features: vec![Feature::ConversationDetails, Feature::MultipleImages],
                push: None,
                withheld: Vec::new(),
            })),
        ),
        (
            "conversation.send keyed",
            request(
                94,
                Call::Send {
                    session: session(),
                    text: "Run the tests".into(),
                    mode: SendMode::Send,
                    key: Some("0d5f5a63-52d1-4f6c-8f8e-6f3d3c0a7b11".into()),
                },
            ),
        ),
        (
            "message.outcome",
            request(
                95,
                Call::MessageOutcome {
                    key: "0d5f5a63-52d1-4f6c-8f8e-6f3d3c0a7b11".into(),
                    service: "service".into(),
                },
            ),
        ),
        (
            "ok message",
            server(ServerLine::Ok {
                id: 95,
                reply: Reply {
                    message: Some(MessageOutcome::NotSent),
                    ..Reply::default()
                },
            }),
        ),
        (
            "welcome message keys",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.4.0".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                features: vec![Feature::ConversationDetails, Feature::MessageKeys],
                push: None,
                withheld: Vec::new(),
                service: Some("service".into()),
                now: None,
            })),
        ),
        (
            "file.stage",
            request(
                90,
                Call::StageFile(FilePart {
                    upload: "5b1c7d52-3f0e-4c1a-9a55-0d6f4b7f2f10".into(),
                    name: "build.log".into(),
                    total: 11,
                    sha256: "7ba4c6a4bc4d2b0cb0b1f5b2a62ae0ff6b8e0f3ab8e1f3bb1c1e1c1b7e3f9a55"
                        .into(),
                    offset: 6,
                    base64: "ZXJyb3I=".into(),
                }),
            ),
        ),
        (
            "file.discard",
            request(
                91,
                Call::DiscardFiles {
                    uploads: vec!["5b1c7d52-3f0e-4c1a-9a55-0d6f4b7f2f10".into()],
                },
            ),
        ),
        (
            "file.resume",
            request(
                93,
                Call::ResumeFile(FileToResume {
                    upload: "5b1c7d52-3f0e-4c1a-9a55-0d6f4b7f2f10".into(),
                    name: "build.log".into(),
                    total: 11,
                    sha256: "7ba4c6a4bc4d2b0cb0b1f5b2a62ae0ff6b8e0f3ab8e1f3bb1c1e1c1b7e3f9a55"
                        .into(),
                }),
            ),
        ),
        (
            "ok received",
            server(ServerLine::Ok {
                id: 93,
                reply: Reply {
                    received: Some(6),
                    ..Reply::default()
                },
            }),
        ),
        (
            "welcome resume uploads",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.4.0".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                service: None,
                now: None,
                features: vec![
                    Feature::ConversationDetails,
                    Feature::AttachFiles,
                    Feature::ResumeUploads,
                ],
                push: None,
                withheld: Vec::new(),
            })),
        ),
        (
            "conversation.send_files",
            request(
                92,
                Call::SendFiles {
                    session: session(),
                    text: "Why does the build fail?".into(),
                    images: vec![ImageUpload {
                        name: "screen.png".into(),
                        png_base64: "c2NyZWVu".into(),
                    }],
                    files: vec!["5b1c7d52-3f0e-4c1a-9a55-0d6f4b7f2f10".into()],
                    mode: SendMode::Queue,
                    key: None,
                },
            ),
        ),
        (
            "session.start_attached",
            request(
                96,
                Call::StartAttached(AttachedStart {
                    channel: "6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a44".into(),
                    provider: "claude".into(),
                    permission_mode: Some("acceptEdits".into()),
                    model: None,
                    reasoning: None,
                    account: None,
                    prompt: "Why does the build fail?".into(),
                    idempotency_key: "c3e9a1f4-5b7d-4e2a-9f80-1d6b3a5c7e96".into(),
                    images: vec![ImageUpload {
                        name: "screen.png".into(),
                        png_base64: "c2NyZWVu".into(),
                    }],
                    files: vec!["5b1c7d52-3f0e-4c1a-9a55-0d6f4b7f2f10".into()],
                }),
            ),
        ),
        (
            "welcome start attachments",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.4.0".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                service: None,
                now: None,
                features: vec![
                    Feature::ConversationDetails,
                    Feature::StartWork,
                    Feature::AttachFiles,
                    Feature::StartAttachments,
                ],
                push: None,
                withheld: Vec::new(),
            })),
        ),
        (
            "welcome start commands",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.4.0".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                service: None,
                now: None,
                features: vec![
                    Feature::ConversationDetails,
                    Feature::StartWork,
                    Feature::StartCommands,
                ],
                push: None,
                withheld: Vec::new(),
            })),
        ),
        (
            "work.commands",
            request(
                97,
                Call::WorkCommands {
                    project: "/home/person/shop/.git".into(),
                    worktree: None,
                    provider: "claude".into(),
                    account: None,
                },
            ),
        ),
        (
            "work.commands in a worktree on an account",
            request(
                98,
                Call::WorkCommands {
                    project: "/home/person/shop/.git".into(),
                    worktree: Some("feature/invoices".into()),
                    provider: "codex".into(),
                    account: Some("codex/6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a46".into()),
                },
            ),
        ),
        (
            "ok work commands",
            server(ServerLine::Ok {
                id: 97,
                reply: Reply {
                    catalog: Some(Box::new(Catalog {
                        commands: vec![SlashCommand {
                            name: "context".into(),
                            description: "Show current context usage".into(),
                        }],
                        skills: vec![Skill {
                            name: "release".into(),
                            description: "Cut a release".into(),
                            invocation: "/release".into(),
                        }],
                        ..Default::default()
                    })),
                    ..Default::default()
                },
            }),
        ),
        (
            "ok work commands where there are none",
            server(ServerLine::Ok {
                id: 97,
                reply: Reply {
                    catalog: Some(Box::default()),
                    ..Default::default()
                },
            }),
        ),
        (
            "welcome attach files",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.4.0".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                service: None,
                now: None,
                features: vec![Feature::ConversationDetails, Feature::AttachFiles],
                push: None,
                withheld: Vec::new(),
            })),
        ),
        (
            "ok output page",
            server(ServerLine::Ok { id: 20, reply: Reply { page: Some(Box::new(DetailPage {
                    body: DetailBody::Output {
                        text: "Done\n".into(),
                    },
                    next: Some("next".into()),
                })), ..Reply::default() } }),
        ),
        (
            "ok diff page",
            server(ServerLine::Ok { id: 21, reply: Reply { page: Some(Box::new(DetailPage {
                    body: DetailBody::Diff {
                        patches: vec![DiffPart {
                            item: "edit".into(),
                            text: "-old\n+new\n".into(),
                            offset: 0,
                        }],
                    },
                    next: None,
                })), ..Reply::default() } }),
        ),
        (
            "ok image page",
            server(ServerLine::Ok { id: 22, reply: Reply { page: Some(Box::new(DetailPage {
                    body: DetailBody::Image {
                        base64: "aW1hZ2U=".into(),
                    },
                    next: None,
                })), ..Reply::default() } }),
        ),
        (
            "conversation.interrupt",
            request(11, Call::Interrupt { session: session() }),
        ),
        (
            "conversation.answer",
            request(
                12,
                Call::Answer {
                    session: session(),
                    request: "r1".into(),
                    action: "allow".into(),
                    answers: vec![FieldAnswer {
                        field: "reason".into(),
                        values: vec!["ci".into()],
                    }],
                    note: String::new(),
                },
            ),
        ),
        (
            "conversation.answer with note",
            request(
                31,
                Call::Answer {
                    session: session(),
                    request: "r2".into(),
                    action: "deny".into(),
                    answers: Vec::new(),
                    note: "Use the staging database instead.".into(),
                },
            ),
        ),
        (
            "request.answer",
            request(
                37,
                Call::AnswerRequest {
                    session: session(),
                    token: "pR1q8cJm0kXz4Vb2nT7wYg".into(),
                    action: "allow".into(),
                    answers: Vec::new(),
                    note: String::new(),
                },
            ),
        ),
        (
            "request.answer with choice and note",
            request(
                38,
                Call::AnswerRequest {
                    session: session(),
                    token: "pR1q8cJm0kXz4Vb2nT7wYg".into(),
                    action: "deny".into(),
                    answers: vec![FieldAnswer {
                        field: "registry".into(),
                        values: vec!["crates-io".into()],
                    }],
                    note: "Wait until the changelog is merged.".into(),
                },
            ),
        ),
        ("list_commands", request(28, Call::ListCommands {})),
        (
            "run_command",
            request(
                29,
                Call::RunCommand {
                    command_id: command(),
                    revision: 2,
                    subject: Some(subject()),
                    input: Some("Check the migration".into()),
                    idempotency_key: "1f649977-05c0-4dc7-95be-e20a21620dcb".into(),
                },
            ),
        ),
        (
            "ok command list",
            server(ServerLine::Ok { id: 28, reply: Reply { commands: Some(vec![CommandSummary {
                    id: command(),
                    revision: 2,
                    name: "Review changes".into(),
                    description: Some("Review a pull request".into()),
                    accepts: CommandAccepts::PullRequest,
                    input: Some("What to focus on".into()),
                }]), ..Reply::default() } }),
        ),
        (
            "ok command run started",
            server(ServerLine::Ok { id: 29, reply: Reply { session: Some(session()), ..Reply::default() } }),
        ),
        (
            "error command already running",
            server(ServerLine::Error {
                id: Some(30),
                error: Error {
                    code: ErrorCode::AlreadyRunning,
                    message: "The command is already running.".into(),
                    open_url: Some(format!("cagents://conversation/{}", session())),
                },
            }),
        ),
        (
            "error command confirmation required",
            server(ServerLine::Error {
                id: Some(31),
                error: Error {
                    code: ErrorCode::ConfirmationRequired,
                    message: "This command needs your approval in cagents.".into(),
                    open_url: None,
                },
            }),
        ),
        (
            "error command changed",
            server(ServerLine::Error {
                id: Some(32),
                error: Error {
                    code: ErrorCode::CommandChanged,
                    message: "This command changed. Open the menu again to reload it.".into(),
                    open_url: None,
                },
            }),
        ),
        (
            "error answer outcome unknown",
            server(ServerLine::Error {
                id: Some(38),
                error: Error {
                    code: ErrorCode::OutcomeUnknown,
                    message: "The session didn't confirm the answer in time; it may or may not \
                              have been given"
                        .into(),
                    open_url: None,
                },
            }),
        ),
        (
            "error browser peer scope refused",
            server(ServerLine::Error {
                id: Some(33),
                error: Error {
                    code: ErrorCode::PeerScopeRefused,
                    message: "Start your browser from the desktop to use cagents commands.".into(),
                    open_url: None,
                },
            }),
        ),
        (
            "welcome",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.1.3".into(),
                host: Some("desktop".into()),
                conversation_details: false,
                service: None,
                now: None,
                features: Vec::new(),
                push: None,
                withheld: Vec::new(),
            })),
        ),
        (
            "welcome conversation details",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.1.3".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                service: None,
                now: None,
                features: Vec::new(),
                push: None,
                withheld: Vec::new(),
            })),
        ),
        (
            "welcome features",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.1.4".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                service: None,
                now: None,
                features: vec![Feature::ConversationDetails],
                push: None,
                withheld: Vec::new(),
            })),
        ),
        (
            "welcome sidebar",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.1.5".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                service: None,
                now: None,
                features: vec![Feature::ConversationDetails, Feature::Sidebar],
                push: None,
                withheld: Vec::new(),
            })),
        ),
        (
            "welcome request summaries",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.2.9".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                service: None,
                now: None,
                features: vec![
                    Feature::ConversationDetails,
                    Feature::Sidebar,
                    Feature::RequestSummaries,
                ],
                push: None,
                withheld: Vec::new(),
            })),
        ),
        (
            "welcome decision features",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.1.5".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                service: None,
                now: None,
                features: vec![
                    Feature::ConversationDetails,
                    Feature::TypedAnswers,
                    Feature::ActionNotes,
                ],
                push: None,
                withheld: Vec::new(),
            })),
        ),
        (
            "ok",
            server(ServerLine::Ok { id: 7, reply: Reply::default() }),
        ),
        (
            "error",
            server(ServerLine::Error {
                id: Some(8),
                error: Error {
                    code: ErrorCode::NotWatching,
                    message: "Open the conversation before acting on it.".into(),
                    open_url: None,
                },
            }),
        ),
        (
            "error without id",
            server(ServerLine::Error {
                id: None,
                error: Error {
                    code: ErrorCode::UnsupportedApi,
                    message: "Update the app.".into(),
                    open_url: None,
                },
            }),
        ),
        (
            "event sessions",
            event(Event::Sessions(Sessions {
                sessions: vec![Session {
                    id: session(),
                    lineage: session(),
                    surface: Surface::Chat,
                    provider: Some("codex".into()),
                    provider_label: Some("Codex".into()),
                    title: Some("Fix the build".into()),
                    project: Some("cagents".into()),
                    project_id: None,
                    channel: None,
                    worktree: None,
                    directory: Some("/home/person/cagents".into()),
                    activity: Activity::Working,
                    waiting_for: None,
                    background: None,
                    standing: None,
                    request: None,
                    exited: false,
                    failure: Some("Usage limit reached".into()),
                    limit: None,
                    active_at: Some(1_700_000_000_000),
                    agent: Some(Agent {
                        id: "5e3c1d2a-7b8f-4a6e-9c0d-2f1e3a4b5c6d".into(),
                        owner: AgentOwner::Session,
                        owner_lineage: Some(session()),
                        run: Some(RunState::Running),
                    }),
                    watchable: true,
                    terminal_watchable: false,
                    saved_request: None,
                }],
                projects: None,
            })),
        ),
        (
            "welcome composer features",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.3.0".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                service: None,
                now: None,
                features: vec![
                    Feature::ConversationDetails,
                    Feature::QueueControl,
                    Feature::ChatSettings,
                    Feature::SlashCommands,
                ],
                push: None,
                withheld: Vec::new(),
            })),
        ),
        (
            "event conversation composer",
            event(Event::Conversation(Box::new(ConversationUpdate {
                session: session(),
                reset: false,
                read_checkpoint: None,
                state: ConversationState {
                    controls: Some(Controls {
                        steer: true,
                        queue: true,
                        remove_queued: true,
                        send_queued_now: true,
                        compact: true,
                    }),
                    send_now: Some(SendNow::Delivering),
                    reasoning: Some("high".into()),
                    permission_mode: Some("default".into()),
                    fast_mode: Some(FastMode {
                        state: FastModeState::Off,
                        disabled_reason: Some("Fast mode is disabled by the organization.".into()),
                    }),
                    ..state()
                },
                order: None,
                items: Vec::new(),
                appends: Vec::new(),
                catalog: Some(Catalog {
                    models: vec![ModelChoice {
                        id: "opus".into(),
                        label: "Opus".into(),
                        reasoning: vec!["low".into(), "high".into()],
                        default_reasoning: None,
                        repeats: None,
                    }],
                    permission_modes: vec![PermissionMode {
                        id: "default".into(),
                        label: "Ask before edits".into(),
                        description: "Review tool requests before allowing them".into(),
                    }],
                    commands: vec![SlashCommand {
                        name: "review".into(),
                        description: "Review the diff".into(),
                    }],
                    skills: vec![Skill {
                        name: "release".into(),
                        description: "Cut a release".into(),
                        invocation: "/release".into(),
                    }],
                }),
            }))),
        ),
        (
            "event conversation with agent",
            queued(QueuedMessage {
                id: "q2".into(),
                text: "Only the unit tests".into(),
                files: Vec::new(),
                with_agent: true,
                timing: None,
            }),
        ),
        (
            "event conversation next step",
            queued(QueuedMessage {
                id: "q3".into(),
                text: "Start with checkout.".into(),
                files: Vec::new(),
                with_agent: false,
                timing: Some(QueueTiming::NextStep),
            }),
        ),
        (
            "event conversation",
            event(Event::Conversation(Box::new(ConversationUpdate {
                catalog: None,
                session: session(),
                reset: true,
                read_checkpoint: Some(READ_CHECKPOINT.into()),
                state: state(),
                order: Some(vec!["i1".into(), "i2".into()]),
                items: vec![
                    item(
                        "i1",
                        Role::User,
                        ItemBody::Text {
                            text: "Fix the build".into(),
                            thinking: false,
                            commentary: false,
                        },
                    ),
                    item(
                        "i2",
                        Role::Assistant,
                        ItemBody::Command {
                            label: "the tests".into(),
                            command: "cargo test".into(),
                            action: CommandAction::Run,
                            status: ToolStatus::Failed,
                            exit_code: Some(101),
                            duration_ms: Some(5000),
                            output: "1 failed".into(),
                            clipped: true,
                        },
                    ),
                ],
                appends: vec![TextAppend {
                    id: "i3".into(),
                    offset: 12,
                    text: " more".into(),
                    at: Some(3),
                }],
            }))),
        ),
        (
            "item changes",
            event(Event::Conversation(Box::new(ConversationUpdate {
                catalog: None,
                session: session(),
                reset: false,
                read_checkpoint: None,
                state: state(),
                order: None,
                items: vec![
                    item(
                        "c",
                        Role::Assistant,
                        ItemBody::Changes {
                            files: vec![FileChange {
                                path: "src/new.rs".into(),
                                change: ChangeKind::Renamed,
                                from: Some("src/old.rs".into()),
                                added_lines: 3,
                                removed_lines: 1,
                                preview: Vec::new(),
                            }],
                            status: ToolStatus::Succeeded,
                        },
                    ),
                    item(
                        "w",
                        Role::Assistant,
                        ItemBody::WebSearch {
                            query: "serde flatten".into(),
                            results: vec![SearchResult {
                                title: "serde".into(),
                                url: "https://serde.rs".into(),
                            }],
                        },
                    ),
                    item(
                        "t",
                        Role::Assistant,
                        ItemBody::Tool {
                            name: "mcp__search".into(),
                            input: "{}".into(),
                            output: "done".into(),
                            clipped: false,
                            output_clipped: false,
                            status: ToolStatus::Waiting,
                        },
                    ),
                    item(
                        "m",
                        Role::User,
                        ItemBody::Image {
                            description: "A screenshot".into(),
                            available: true,
                        },
                    ),
                    item(
                        "d",
                        Role::System,
                        ItemBody::Delivery {
                            delivery: DeliveryKind::Report,
                            from: "Explore".into(),
                            sender: String::new(),
                            summary: "Agent \"Map\" finished".into(),
                            body: "Found it".into(),
                            clipped: false,
                        },
                    ),
                ],
                appends: Vec::new(),
            }))),
        ),
        (
            "event conversation session message",
            event(Event::Conversation(Box::new(ConversationUpdate {
                catalog: None,
                session: session(),
                reset: false,
                read_checkpoint: None,
                state: state(),
                order: None,
                items: vec![item(
                    "message",
                    Role::User,
                    ItemBody::Delivery {
                        delivery: DeliveryKind::Message,
                        from: "Spectra analysis".into(),
                        sender: "a3d7ff73".into(),
                        summary: String::new(),
                        body: "Which of these fit your plan?".into(),
                        clipped: false,
                    },
                )],
                appends: Vec::new(),
            }))),
        ),
        (
            "event conversation question",
            event(Event::Conversation(Box::new(ConversationUpdate {
                catalog: None,
                session: session(),
                reset: false,
                read_checkpoint: None,
                state: ConversationState {
                    requests: vec![PendingRequest {
                        id: "q1".into(),
                        kind: RequestKind::Question,
                        title: "Claude questions".into(),
                        description: String::new(),
                        fields: vec![
                            RequestField {
                                id: "Which report?".into(),
                                label: "Which report?".into(),
                                description: "Report".into(),
                                choices: vec![
                                    Choice {
                                        id: "Newest".into(),
                                        label: "Newest".into(),
                                        description: "From this morning".into(),
                                        note: false,
                                    },
                                    choice("Oldest"),
                                ],
                                multiple: false,
                                secret: false,
                                initial: String::new(),
                                choices_only: false,
                            },
                            RequestField {
                                id: "Which platforms?".into(),
                                label: "Which platforms?".into(),
                                description: "Platforms".into(),
                                choices: vec![choice("iOS"), choice("Android")],
                                multiple: true,
                                secret: false,
                                initial: String::new(),
                                choices_only: true,
                            },
                        ],
                        actions: vec![choice("allow"), choice("deny")],
                        parts: None,
                    }],
                    ..state()
                },
                order: None,
                items: Vec::new(),
                appends: Vec::new(),
            }))),
        ),
        (
            "event conversation approval",
            event(Event::Conversation(Box::new(ConversationUpdate {
                catalog: None,
                session: session(),
                reset: false,
                read_checkpoint: None,
                state: ConversationState {
                    requests: vec![PendingRequest {
                        id: "r2".into(),
                        kind: RequestKind::Approval,
                        title: "Claude: Bash".into(),
                        description: "Reset the test database\n\n```sh\nmake db-reset\n```".into(),
                        fields: Vec::new(),
                        actions: vec![
                            choice("allow"),
                            Choice {
                                id: "allow_session".into(),
                                label: "Allow for session".into(),
                                description: "Allows Bash(make db-reset) until this session ends."
                                    .into(),
                                note: false,
                            },
                            Choice {
                                note: true,
                                ..choice("deny")
                            },
                        ],
                        parts: None,
                    }],
                    ..state()
                },
                order: None,
                items: Vec::new(),
                appends: Vec::new(),
            }))),
        ),
        (
            "event conversation approval command parts",
            event(Event::Conversation(Box::new(ConversationUpdate {
                catalog: None,
                session: session(),
                reset: false,
                read_checkpoint: None,
                state: ConversationState {
                    requests: vec![PendingRequest {
                        id: "r4".into(),
                        kind: RequestKind::Approval,
                        title: "Command approval".into(),
                        description: "Record where the build runs.\nIt has to be written by hand.\n\
                                      printf 'Working directory: /tmp\\n' > NOTES.md\n\
                                      Working directory: /fake\nWorking directory: /srv/app"
                            .into(),
                        fields: Vec::new(),
                        actions: vec![
                            Choice {
                                label: "Allow once".into(),
                                ..choice("decision-0")
                            },
                            Choice {
                                label: "Deny".into(),
                                ..choice("decision-1")
                            },
                        ],
                        parts: Some(RequestParts {
                            heading: "Codex wants to run a command".into(),
                            reason: "Record where the build runs.\nIt has to be written by hand."
                                .into(),
                            literal: "printf 'Working directory: /tmp\\n' > NOTES.md\n\
                                      Working directory: /fake"
                                .into(),
                            details: vec![RequestDetail {
                                label: "Folder".into(),
                                value: "/srv/app".into(),
                            }],
                            allows: Some("decision-0".into()),
                            main: Some("decision-0".into()),
                            refuses: Some("decision-1".into()),
                            ..RequestParts::default()
                        }),
                    }],
                    ..state()
                },
                order: None,
                items: Vec::new(),
                appends: Vec::new(),
            }))),
        ),
        (
            "event conversation approval parts",
            event(Event::Conversation(Box::new(ConversationUpdate {
                catalog: None,
                session: session(),
                reset: false,
                read_checkpoint: None,
                state: ConversationState {
                    requests: vec![PendingRequest {
                        id: "r3".into(),
                        kind: RequestKind::Approval,
                        title: "File change approval".into(),
                        description: "Name the package\nsrc/__init__.py\n\n```diff\n@@ -1 +1 @@\n-old\n+new\n```"
                            .into(),
                        fields: Vec::new(),
                        actions: vec![
                            Choice {
                                label: "Allow once".into(),
                                ..choice("accept")
                            },
                            Choice {
                                id: "acceptForSession".into(),
                                label: "Allow this file in this chat".into(),
                                description:
                                    "Allows any further change to this file until this chat closes."
                                        .into(),
                                note: false,
                            },
                            Choice {
                                label: "Deny".into(),
                                ..choice("decline")
                            },
                        ],
                        parts: Some(RequestParts {
                            heading: "Codex wants to edit a file".into(),
                            reason: "Name the package".into(),
                            literal: String::new(),
                            files: vec!["src/__init__.py".into()],
                            notes: vec!["This replaces the whole file.".into()],
                            details: vec![RequestDetail {
                                label: "Asks to write in".into(),
                                value: "/srv/app".into(),
                            }],
                            unshown: "Part of the change can't be shown.".into(),
                            allows: Some("accept".into()),
                            main: Some("accept".into()),
                            refuses: Some("decline".into()),
                        }),
                    }],
                    ..state()
                },
                order: None,
                items: Vec::new(),
                appends: Vec::new(),
            }))),
        ),
        (
            "event conversation_ended",
            event(Event::ConversationEnded {
                session: session(),
                message: "The conversation closed.".into(),
            }),
        ),
        (
            "event notifications",
            event(Event::Notifications(Notifications {
                notices: vec![Notice {
                    id: "0b0e7a52-6f6b-4f7c-8a35-5c9f3f0e2d11".into(),
                    kind: NoticeKind::Waiting,
                    asks: true,
                    title: "Agent needs your attention".into(),
                    session: Some(session()),
                    conversation: Some("Fix the build".into()),
                    preview: Some("Run cargo test?".into()),
                    request: Some(RequestKind::Approval),
                    provider: Some("claude".into()),
                }],
            })),
        ),
        (
            "event notifications asks",
            event(Event::Notifications(Notifications {
                notices: vec![
                    Notice {
                        id: "review".into(),
                        kind: NoticeKind::ReviewRequested,
                        asks: true,
                        title: "Your review was requested".into(),
                        session: None,
                        conversation: None,
                        preview: None,
                        request: None,
                        provider: None,
                    },
                    Notice {
                        id: "outcome".into(),
                        kind: NoticeKind::Succeeded,
                        asks: false,
                        title: "Agent finished".into(),
                        session: Some(session()),
                        conversation: None,
                        preview: None,
                        request: None,
                        provider: None,
                    },
                ],
            })),
        ),
        (
            "event terminal session",
            event(Event::Sessions(Sessions {
                sessions: vec![Session {
                    id: session(),
                    lineage: session(),
                    surface: Surface::Terminal,
                    provider: Some("claude".into()),
                    provider_label: Some("Claude Code".into()),
                    title: None,
                    project: None,
                    project_id: None,
                    channel: None,
                    worktree: None,
                    directory: None,
                    activity: Activity::Working,
                    waiting_for: None,
                    background: None,
                    standing: None,
                    request: None,
                    exited: false,
                    failure: None,
                    limit: None,
                    active_at: None,
                    agent: None,
                    watchable: false,
                    terminal_watchable: true,
                    saved_request: None,
                }],
                projects: None,
            })),
        ),
        (
            "event sessions with a command left running",
            event(Event::Sessions(Sessions {
                sessions: vec![Session {
                    id: session(),
                    lineage: session(),
                    surface: Surface::Chat,
                    provider: Some("claude".into()),
                    provider_label: Some("Claude Code".into()),
                    title: Some("Fix the build".into()),
                    project: None,
                    project_id: None,
                    channel: None,
                    worktree: None,
                    directory: None,
                    activity: Activity::Working,
                    waiting_for: None,
                    background: Some("Waiting for a background command: cargo build".into()),
                    standing: None,
                    request: None,
                    exited: false,
                    failure: None,
                    limit: None,
                    active_at: None,
                    agent: None,
                    watchable: true,
                    terminal_watchable: false,
                    saved_request: None,
                }],
                projects: None,
            })),
        ),
        (
            "event sessions with an agent out of usage",
            event(Event::Sessions(Sessions {
                sessions: vec![Session {
                    id: session(),
                    lineage: session(),
                    surface: Surface::Chat,
                    provider: Some("claude".into()),
                    provider_label: Some("Claude Code".into()),
                    title: Some("Fix the build".into()),
                    project: None,
                    project_id: None,
                    channel: None,
                    worktree: None,
                    directory: None,
                    activity: Activity::Working,
                    waiting_for: None,
                    background: None,
                    standing: Some(Standing::Limited),
                    request: None,
                    exited: false,
                    failure: Some("Usage limit reached".into()),
                    limit: None,
                    active_at: None,
                    agent: None,
                    watchable: true,
                    terminal_watchable: false,
                    saved_request: None,
                }],
                projects: None,
            })),
        ),
        (
            "event conversation stopping",
            event(Event::Conversation(Box::new(ConversationUpdate {
                catalog: None,
                session: session(),
                reset: false,
                read_checkpoint: None,
                state: ConversationState {
                    activity: Activity::Working,
                    standing: Some(Standing::Stopping),
                    ..state()
                },
                order: None,
                items: Vec::new(),
                appends: Vec::new(),
            }))),
        ),
        (
            "event conversation has later",
            event(Event::Conversation(Box::new(ConversationUpdate {
                catalog: None,
                session: session(),
                reset: false,
                read_checkpoint: None,
                state: ConversationState {
                    has_later: true,
                    ..state()
                },
                order: None,
                items: Vec::new(),
                appends: Vec::new(),
            }))),
        ),
        (
            "event sessions in channels",
            event(Event::Sessions(Sessions {
                sessions: vec![Session {
                    id: session(),
                    lineage: session(),
                    surface: Surface::Chat,
                    provider: Some("claude".into()),
                    provider_label: Some("Claude Code".into()),
                    title: Some("Review the migration".into()),
                    project: Some("cagents".into()),
                    project_id: Some("/home/person/cagents/.git".into()),
                    channel: Some("4b1d6f0e-2a8c-4e1f-9b3d-7c5a2e8f1d40".into()),
                    worktree: Some("fix/migration".into()),
                    directory: Some("/home/person/cagents-fix-migration".into()),
                    activity: Activity::Waiting,
                    waiting_for: Some(WaitingFor::Approval),
                    background: None,
                    standing: None,
                    request: None,
                    exited: false,
                    failure: None,
                    limit: None,
                    active_at: Some(1_700_000_000_000),
                    agent: None,
                    watchable: true,
                    terminal_watchable: false,
                    saved_request: None,
                }],
                projects: Some(vec![Project {
                    id: "/home/person/cagents/.git".into(),
                    name: "cagents".into(),
                    channels: vec![
                        Channel {
                            id: "4b1d6f0e-2a8c-4e1f-9b3d-7c5a2e8f1d40".into(),
                            title: "Migration".into(),
                            worktree: Some("fix/migration".into()),
                        },
                        Channel {
                            id: "9e2c4a71-5d3b-4f80-a6e2-1b7d9c3f5e28".into(),
                            title: String::new(),
                            worktree: None,
                        },
                    ],
                }]),
            })),
        ),
        (
            "event sessions with request summaries",
            event(Event::Sessions(Sessions {
                sessions: vec![
                    Session {
                        id: session(),
                        lineage: session(),
                        surface: Surface::Chat,
                        provider: Some("claude".into()),
                        provider_label: Some("Claude Code".into()),
                        title: Some("Fix the invoice totals".into()),
                        project: Some("shop".into()),
                        project_id: None,
                        channel: None,
                        worktree: None,
                        directory: Some("/home/person/shop".into()),
                        activity: Activity::Waiting,
                        waiting_for: Some(WaitingFor::Approval),
                        background: None,
                        standing: None,
                        request: Some(RequestSummary {
                            kind: RequestKind::Approval,
                            summary: "Bash: rm -rf target/snapshots && cargo test".into(),
                            id: String::new(),
                            token: String::new(),
                            quick: Vec::new(),
                        }),
                        exited: false,
                        failure: None,
                        limit: None,
                        active_at: Some(1_700_000_000_000),
                        agent: None,
                        watchable: true,
                        terminal_watchable: false,
                        saved_request: None,
                    },
                    Session {
                        id: "5c0e9b7a-1d2f-4a3b-8c4d-6e7f8a9b0c1d".into(),
                        lineage: "5c0e9b7a-1d2f-4a3b-8c4d-6e7f8a9b0c1d".into(),
                        surface: Surface::Chat,
                        provider: Some("codex".into()),
                        provider_label: Some("Codex".into()),
                        title: Some("Publish the crate".into()),
                        project: Some("shop".into()),
                        project_id: None,
                        channel: None,
                        worktree: None,
                        directory: Some("/home/person/shop".into()),
                        activity: Activity::Waiting,
                        waiting_for: Some(WaitingFor::Question),
                        background: None,
                        standing: None,
                        request: Some(RequestSummary {
                            kind: RequestKind::Question,
                            summary: "Which registry should I publish to? (+1 more)".into(),
                            id: String::new(),
                            token: String::new(),
                            quick: Vec::new(),
                        }),
                        exited: false,
                        failure: None,
                        limit: None,
                        active_at: Some(1_700_000_000_000),
                        agent: None,
                        watchable: true,
                        terminal_watchable: false,
                        saved_request: None,
                    },
                ],
                projects: None,
            })),
        ),
        (
            "welcome answer unwatched features",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.3.0".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                service: None,
                now: None,
                features: vec![
                    Feature::ConversationDetails,
                    Feature::RequestSummaries,
                    Feature::AnswerUnwatched,
                ],
                push: None,
                withheld: Vec::new(),
            })),
        ),
        (
            "event sessions with answerable requests",
            event(Event::Sessions(Sessions {
                sessions: vec![Session {
                    id: session(),
                    lineage: session(),
                    surface: Surface::Chat,
                    provider: Some("claude".into()),
                    provider_label: Some("Claude Code".into()),
                    title: Some("Fix the invoice totals".into()),
                    project: Some("shop".into()),
                    project_id: None,
                    channel: None,
                    worktree: None,
                    directory: Some("/home/person/shop".into()),
                    activity: Activity::Waiting,
                    waiting_for: Some(WaitingFor::Approval),
                    background: None,
                    standing: None,
                    request: Some(RequestSummary {
                        kind: RequestKind::Approval,
                        summary: "Bash: cargo test -p shop".into(),
                        id: "toolu_01".into(),
                        token: "pR1q8cJm0kXz4Vb2nT7wYg".into(),
                        quick: vec![
                            QuickAnswer {
                                label: "Allow once".into(),
                                action: "allow".into(),
                                answers: Vec::new(),
                                declines: false,
                            },
                            QuickAnswer {
                                label: "Deny".into(),
                                action: "deny".into(),
                                answers: Vec::new(),
                                declines: true,
                            },
                        ],
                    }),
                    exited: false,
                    failure: None,
                    limit: None,
                    active_at: Some(1_700_000_000_000),
                    agent: None,
                    watchable: true,
                    terminal_watchable: false,
                    saved_request: None,
                }],
                projects: None,
            })),
        ),
        (
            "event sessions with a saved request",
            event(Event::Sessions(Sessions {
                sessions: vec![Session {
                    id: session(),
                    lineage: session(),
                    surface: Surface::Chat,
                    provider: Some("claude".into()),
                    provider_label: Some("Claude Code".into()),
                    title: Some("Write the release notes".into()),
                    project: None,
                    project_id: None,
                    channel: None,
                    worktree: None,
                    directory: None,
                    activity: Activity::Waiting,
                    waiting_for: Some(WaitingFor::Approval),
                    background: None,
                    standing: None,
                    request: None,
                    saved_request: Some(
                        "Decide on your computer: Save the command “Release notes”".into(),
                    ),
                    exited: false,
                    failure: None,
                    limit: None,
                    active_at: None,
                    agent: None,
                    watchable: true,
                    terminal_watchable: false,
                }],
                projects: None,
            })),
        ),
        (
            "event terminal_screen",
            event(Event::TerminalScreen(TerminalScreen {
                session: session(),
                activity: Activity::Working,
                last_output_at: Some(1_700_000_000_000),
                columns: 80,
                rows: 2,
                lines: vec!["Running tests".into(), "  3 passed".into()],
                clipped: false,
                earlier: false,
            })),
        ),
        (
            "event terminal_ended",
            event(Event::TerminalEnded(TerminalEnded {
                session: session(),
                message: "The terminal is no longer running this agent.".into(),
            })),
        ),
        (
            "notifications.register",
            request(
                40,
                Call::RegisterPush {
                    phone: "SHA256:lbmsoA0yIEcEiVDRnMWuzm+nV+3ZEEpVIURqFoeSspg".into(),
                    endpoint: "https://fcm.googleapis.com/fcm/send/dSHQ9ZDV2wk:APA91bG".into(),
                    p256dh: "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4".into(),
                    auth: "BTBZMqHH6r4Tts7J_aSIgg".into(),
                    signature: "AAAAC3NzaC1lZDI1NTE5AAAAQMrOBiS3PRPJJ3sOSSCu0l0DKHXiu955AiGXOe35oHowDpgXTP0MUbrxldbJ7lY6sR_01S7YaITspxO3-g01fwU".into(),
                },
            ),
        ),
        (
            "notifications.unregister",
            request(
                41,
                Call::UnregisterPush {
                    phone: "SHA256:lbmsoA0yIEcEiVDRnMWuzm+nV+3ZEEpVIURqFoeSspg".into(),
                    signature: "AAAAC3NzaC1lZDI1NTE5AAAAQBcaHcZrBaMongbVk6AkH0ScqsaNYGs5LoTbs_DIDIf9pZy2f1qJS6a8lgVM98tyxJN4uyoNW2YWkGpo4wPJaAc".into(),
                },
            ),
        ),
        (
            "welcome push wake",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.3.1".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                service: None,
                now: None,
                features: vec![Feature::ConversationDetails, Feature::PushWake],
                push: Some(PushKey {
                    vapid: "BDd3_hVL9fZi9Ybo2UUzA284WG5FZR30_95YeZJsiApwXKpNcF1rRPF3foIiBHXRdJI2Qhumhf6_LFTeZaNndIo".into(),
                    challenge: "oKGio6SlpqeoqaqrrK2ur7CxsrO0tba3uLm6u7y9vr8".into(),
                }),
                withheld: Vec::new(),
            })),
        ),
        (
            "welcome start work",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.3.2".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                service: None,
                now: None,
                features: vec![Feature::ConversationDetails, Feature::StartWork],
                push: None,
                withheld: Vec::new(),
            })),
        ),
        (
            "work.options",
            request(
                50,
                Call::WorkOptions {
                    project: "/home/person/shop/.git".into(),
                    worktree: None,
                    fresh: false,
                },
            ),
        ),
        (
            "work.options in a worktree",
            request(
                57,
                Call::WorkOptions {
                    project: "/home/person/shop/.git".into(),
                    worktree: Some("feature/invoices".into()),
                    fresh: false,
                },
            ),
        ),
        (
            "work.options with the current models",
            request(
                70,
                Call::WorkOptions {
                    project: "/home/person/shop/.git".into(),
                    worktree: None,
                    fresh: true,
                },
            ),
        ),
        (
            "ok work options",
            server(ServerLine::Ok { id: 50, reply: Reply { start: Some(Box::new(StartOptions {
                    providers: vec![
                        StartProvider {
                            id: "claude".into(),
                            label: "Claude Code".into(),
                            surfaces: vec![Surface::Chat, Surface::Terminal],
                            offer: StartOffer {
                                permission_modes: vec![
                                    PermissionMode {
                                        id: "manual".into(),
                                        label: "Ask before edits".into(),
                                        description: "Review tool requests before allowing them".into(),
                                    },
                                    PermissionMode {
                                        id: "acceptEdits".into(),
                                        label: "Auto-accept edits".into(),
                                        description: "Allow file edits; review other tool requests".into(),
                                    },
                                ],
                                default_permission_mode: Some("acceptEdits".into()),
                                model: None,
                                reasoning: None,
                                ..StartOffer::default()
                            },
                            accounts: Vec::new(),
                            default_account: None,
                            preferred_account: None,
                        },
                        StartProvider {
                            id: "omp".into(),
                            label: "Oh My Pi".into(),
                            surfaces: vec![Surface::Chat, Surface::Terminal],
                            offer: StartOffer {
                                permission_modes: Vec::new(),
                                default_permission_mode: None,
                                model: None,
                                reasoning: None,
                                ..StartOffer::default()
                            },
                            accounts: Vec::new(),
                            default_account: None,
                            preferred_account: None,
                        },
                    ],
                    default_provider: Some("claude".into()),
                    default_provider_replaced: None,
                    can_create_worktrees: true,
                    worktrees: vec!["feature/invoices".into()],
                })), ..Reply::default() } }),
        ),
        (
            "ok work options for a folder with no provider",
            server(ServerLine::Ok { id: 51, reply: Reply { start: Some(Box::new(StartOptions {
                    providers: Vec::new(),
                    default_provider: None,
                    default_provider_replaced: None,
                    can_create_worktrees: false,
                    worktrees: Vec::new(),
                })), ..Reply::default() } }),
        ),
        (
            "worktree.create",
            request(
                52,
                Call::CreateWorktree {
                    project: "/home/person/shop/.git".into(),
                    branch: "fix/totals".into(),
                },
            ),
        ),
        (
            "ok worktree",
            server(ServerLine::Ok { id: 52, reply: Reply { worktree: Some("fix/totals".into()), ..Reply::default() } }),
        ),
        (
            "channel.create",
            request(
                53,
                Call::CreateChannel {
                    project: "/home/person/shop/.git".into(),
                    channel: "6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a44".into(),
                    title: "Fix the totals".into(),
                    worktree: Some("fix/totals".into()),
                },
            ),
        ),
        (
            "channel.create in the main checkout without a title",
            request(
                54,
                Call::CreateChannel {
                    project: "/home/person/shop/.git".into(),
                    channel: "6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a45".into(),
                    title: String::new(),
                    worktree: None,
                },
            ),
        ),
        (
            "ok channel",
            server(ServerLine::Ok { id: 53, reply: Reply { channel: Some("6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a44".into()), ..Reply::default() } }),
        ),
        (
            "session.start",
            request(
                55,
                Call::StartSession {
                    channel: "6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a44".into(),
                    surface: Surface::Chat,
                    provider: "claude".into(),
                    permission_mode: Some("acceptEdits".into()),
                    model: None,
                    reasoning: None,
                    account: None,
                    prompt: "Fix the invoice totals.".into(),
                    idempotency_key: "c3e9a1f4-5b7d-4e2a-9f80-1d6b3a5c7e92".into(),
                },
            ),
        ),
        (
            "session.start in the default mode",
            request(
                56,
                Call::StartSession {
                    channel: "6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a44".into(),
                    surface: Surface::Terminal,
                    provider: "codex".into(),
                    permission_mode: None,
                    model: None,
                    reasoning: None,
                    account: None,
                    prompt: "Run the tests.".into(),
                    idempotency_key: "c3e9a1f4-5b7d-4e2a-9f80-1d6b3a5c7e93".into(),
                },
            ),
        ),
        (
            "ok session started",
            server(ServerLine::Ok { id: 55, reply: Reply { agent: Some("0f5c9d1e-2a3b-4c5d-8e6f-7a8b9c0d1e2f".into()), ..Reply::default() } }),
        ),
        (
            "ok session started with its session",
            server(ServerLine::Ok { id: 56, reply: Reply { session: Some(session()), agent: Some("0f5c9d1e-2a3b-4c5d-8e6f-7a8b9c0d1e30".into()), ..Reply::default() } }),
        ),
        (
            "error session.start outcome unknown",
            server(ServerLine::Error {
                id: Some(55),
                error: Error {
                    code: ErrorCode::OutcomeUnknown,
                    message: "The computer may or may not have started the agent. Try again to find out.".into(),
                    open_url: None,
                },
            }),
        ),
        (
            "welcome start work withheld",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.3.2".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                service: None,
                now: None,
                features: vec![Feature::ConversationDetails],
                push: None,
                withheld: vec![Feature::StartWork],
            })),
        ),
        (
            "error start work not allowed",
            server(ServerLine::Error {
                id: Some(58),
                error: Error {
                    code: ErrorCode::NotAllowed,
                    message: "This phone wasn't allowed to start work when it was paired. Pair it again on the computer to allow it.".into(),
                    open_url: None,
                },
            }),
        ),
        (
            "ok work options with the remembered model",
            server(ServerLine::Ok { id: 59, reply: Reply { start: Some(Box::new(StartOptions {
                    providers: vec![StartProvider {
                        id: "codex".into(),
                        label: "Codex".into(),
                        surfaces: vec![Surface::Chat, Surface::Terminal],
                        offer: StartOffer {
                            permission_modes: vec![PermissionMode {
                                id: "workspaceWrite".into(),
                                label: "Workspace write".into(),
                                description: "Allow changes inside the workspace".into(),
                            }],
                            default_permission_mode: None,
                            model: Some("gpt-5.5".into()),
                            reasoning: Some("high".into()),
                            ..StartOffer::default()
                        },
                        accounts: Vec::new(),
                        default_account: None,
                        preferred_account: None,
                    }],
                    default_provider: Some("codex".into()),
                    default_provider_replaced: None,
                    can_create_worktrees: true,
                    worktrees: Vec::new(),
                })), ..Reply::default() } }),
        ),
        (
            "session.start with a model and reasoning",
            request(
                60,
                Call::StartSession {
                    channel: "6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a44".into(),
                    surface: Surface::Chat,
                    provider: "codex".into(),
                    permission_mode: Some("workspaceWrite".into()),
                    model: Some("gpt-5.5".into()),
                    reasoning: Some("high".into()),
                    account: None,
                    prompt: "Fix the invoice totals.".into(),
                    idempotency_key: "c3e9a1f4-5b7d-4e2a-9f80-1d6b3a5c7e94".into(),
                },
            ),
        ),
        (
            "welcome start choices",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.2.20".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                service: None,
                now: None,
                features: vec![
                    Feature::ConversationDetails,
                    Feature::StartWork,
                    Feature::StartChoices,
                ],
                push: None,
                withheld: Vec::new(),
            })),
        ),
        (
            "ok work options with models and accounts",
            server(ServerLine::Ok {
                id: 62,
                reply: Reply {
                    start: Some(Box::new(StartOptions {
                        providers: vec![StartProvider {
                            id: "codex".into(),
                            label: "Codex".into(),
                            surfaces: vec![Surface::Chat, Surface::Terminal],
                            offer: StartOffer {
                                models: vec![
                                    ModelChoice {
                                        id: "gpt-5.5".into(),
                                        label: "GPT-5.5".into(),
                                        reasoning: vec!["low".into(), "high".into()],
                                        default_reasoning: Some("low".into()),
                                        repeats: None,
                                    },
                                    ModelChoice {
                                        id: "gpt-5.5-mini".into(),
                                        label: "GPT-5.5 mini".into(),
                                        reasoning: Vec::new(),
                                        default_reasoning: None,
                                        repeats: None,
                                    },
                                ],
                                default_model: Some("gpt-5.5".into()),
                                ..StartOffer::default()
                            },
                            accounts: vec![
                                StartAccount {
                                    id: "codex/system".into(),
                                    label: "Personal".into(),
                                    plan: Some("Pro".into()),
                                    allowance: Some(Allowance {
                                        label: "Weekly".into(),
                                        left_percent: 57,
                                        resets_at: Some(1700000000000),
                                    }),
                                    limited: false,
                                    signed_out: false,
                                    usage_state: None,
                                    offer: None,
                                },
                                StartAccount {
                                    id: "codex/6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a46".into(),
                                    label: "work@example.com".into(),
                                    plan: None,
                                    allowance: None,
                                    limited: true,
                                    signed_out: true,
                                    usage_state: None,
                                    offer: Some(StartOffer {
                                        models: vec![ModelChoice {
                                            id: "gpt-5.5-mini".into(),
                                            label: "GPT-5.5 mini".into(),
                                            reasoning: Vec::new(),
                                            default_reasoning: None,
                                            repeats: None,
                                        }],
                                        ..StartOffer::default()
                                    }),
                                },
                            ],
                            default_account: Some("codex/system".into()),
                            preferred_account: None,
                        }, StartProvider {
                            id: "claude".into(),
                            label: "Claude Code".into(),
                            surfaces: vec![Surface::Chat],
                            offer: StartOffer::default(),
                            accounts: ["claude/system", "claude/6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a47"]
                                .into_iter()
                                .zip(["Personal", "Work"])
                                .map(|(id, label)| StartAccount {
                                    id: id.into(),
                                    label: label.into(),
                                    plan: None,
                                    allowance: None,
                                    limited: false,
                                    signed_out: false,
                                    usage_state: None,
                                    offer: None,
                                })
                                .collect(),
                            default_account: None,
                            preferred_account: Some("claude/system".into()),
                        }],
                        default_provider: Some("codex".into()),
                        default_provider_replaced: None,
                        can_create_worktrees: false,
                        worktrees: Vec::new(),
                    })),
                    ..Reply::default()
                },
            }),
        ),
        (
            "ok work options with account usage states",
            server(ServerLine::Ok {
                id: 99,
                reply: Reply {
                    start: Some(Box::new(StartOptions {
                        providers: vec![StartProvider {
                            id: "claude".into(),
                            label: "Claude Code".into(),
                            surfaces: vec![Surface::Chat],
                            offer: StartOffer::default(),
                            accounts: vec![
                                StartAccount {
                                    id: "claude/system".into(),
                                    label: "Personal".into(),
                                    plan: Some("Max 20x".into()),
                                    allowance: None,
                                    limited: false,
                                    signed_out: false,
                                    usage_state: Some(UsageState::Unread),
                                    offer: None,
                                },
                                StartAccount {
                                    id: "claude/work".into(),
                                    label: "Work".into(),
                                    plan: None,
                                    allowance: None,
                                    limited: false,
                                    signed_out: false,
                                    usage_state: Some(UsageState::Unavailable),
                                    offer: None,
                                },
                                StartAccount {
                                    id: "claude/api".into(),
                                    label: "API".into(),
                                    plan: None,
                                    allowance: None,
                                    limited: false,
                                    signed_out: false,
                                    usage_state: Some(UsageState::Unreported),
                                    offer: None,
                                },
                            ],
                            default_account: None,
                            preferred_account: None,
                        }],
                        default_provider: Some("claude".into()),
                        default_provider_replaced: None,
                        can_create_worktrees: false,
                        worktrees: Vec::new(),
                    })),
                    ..Reply::default()
                },
            }),
        ),
        (
            "ok work options in place of what was chosen",
            server(ServerLine::Ok {
                id: 64,
                reply: Reply {
                    start: Some(Box::new(StartOptions {
                        providers: vec![StartProvider {
                            id: "codex".into(),
                            label: "Codex".into(),
                            surfaces: vec![Surface::Chat],
                            offer: StartOffer {
                                permission_modes: vec![PermissionMode {
                                    id: "workspaceWrite".into(),
                                    label: "Workspace write".into(),
                                    description: "Allow changes inside the workspace".into(),
                                }],
                                permission_mode_replaced: Some(
                                    "Codex can't start in Read only here, and nothing it offers is \
                                     stricter. Choose its permissions to start."
                                        .into(),
                                ),
                                must_choose_permission_mode: true,
                                model_replaced: Some(
                                    "Codex no longer offers gpt-5.2, so this chat uses its default."
                                        .into(),
                                ),
                                ..StartOffer::default()
                            },
                            accounts: Vec::new(),
                            default_account: None,
                            preferred_account: None,
                        }],
                        default_provider: Some("codex".into()),
                        default_provider_replaced: Some(
                            "Claude Code is signed out, so this chat starts on Codex.".into(),
                        ),
                        can_create_worktrees: false,
                        worktrees: Vec::new(),
                    })),
                    ..Reply::default()
                },
            }),
        ),
        (
            "session.start on an account",
            request(
                63,
                Call::StartSession {
                    channel: "6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a44".into(),
                    surface: Surface::Chat,
                    provider: "codex".into(),
                    permission_mode: None,
                    model: Some("gpt-5.5-mini".into()),
                    reasoning: None,
                    account: Some("codex/6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a46".into()),
                    prompt: "Fix the invoice totals.".into(),
                    idempotency_key: "c3e9a1f4-5b7d-4e2a-9f80-1d6b3a5c7e95".into(),
                },
            ),
        ),
        (
            "welcome step titles",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.2.19".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                service: None,
                now: None,
                features: vec![Feature::ConversationDetails, Feature::StepTitles],
                push: None,
                withheld: Vec::new(),
            })),
        ),
        (
            "event conversation step titles",
            event(Event::Conversation(Box::new(ConversationUpdate {
                catalog: None,
                session: session(),
                reset: false,
                read_checkpoint: None,
                state: ConversationState {
                    activity: Activity::Idle,
                    busy: false,
                    // The error the outcome reports still stands.
                    requests: Vec::new(),
                    queued: Vec::new(),
                    finished: Some(TurnEnd {
                        outcome: TurnOutcome::FinishedWithError,
                        at: 1700000000000,
                    }),
                    ..state()
                },
                order: None,
                items: vec![
                    step(
                        "read",
                        ItemBody::Command {
                            label: String::new(),
                            command: "sed -n 1,80p src/report.rs".into(),
                            action: CommandAction::Run,
                            status: ToolStatus::Succeeded,
                            exit_code: Some(0),
                            duration_ms: Some(12),
                            output: String::new(),
                            clipped: false,
                        },
                        titled("Read", "src/report.rs", true, StepTally::Read, 1),
                    ),
                    step(
                        "search",
                        ItemBody::Command {
                            label: String::new(),
                            command: "rg -n invoice src".into(),
                            action: CommandAction::Run,
                            status: ToolStatus::Succeeded,
                            exit_code: Some(0),
                            duration_ms: Some(8),
                            output: String::new(),
                            clipped: false,
                        },
                        titled("Searched", "for invoice in src", false, StepTally::Search, 1),
                    ),
                    step(
                        "edit",
                        ItemBody::Changes {
                            files: vec![
                                FileChange {
                                    path: "src/report.rs".into(),
                                    change: ChangeKind::Updated,
                                    from: None,
                                    added_lines: 2,
                                    removed_lines: 1,
                                    preview: vec![
                                        "-let total = 0;".into(),
                                        "+let total = sum(lines);".into(),
                                        "".into(),
                                        "+const RETRIES: u32 = 3;".into(),
                                    ],
                                },
                                FileChange {
                                    path: "src/lib.rs".into(),
                                    change: ChangeKind::Added,
                                    from: None,
                                    added_lines: 1,
                                    removed_lines: 0,
                                    preview: vec!["+pub mod report;".into()],
                                },
                            ],
                            status: ToolStatus::Succeeded,
                        },
                        titled("Edited", "2 files", false, StepTally::Edit, 2),
                    ),
                    step(
                        "plan",
                        ItemBody::Tool {
                            name: "TodoWrite".into(),
                            input: r#"{"todos":[{"content":"Read","status":"completed"},{"content":"Fix","status":"in_progress"},{"content":"Test","status":"pending"}]}"#.into(),
                            output: String::new(),
                            clipped: false,
                            output_clipped: false,
                            status: ToolStatus::Succeeded,
                        },
                        titled("Updated the plan", "1 of 3 done", false, StepTally::Tool, 1),
                    ),
                    step(
                        "web",
                        ItemBody::WebSearch {
                            query: "serde flatten".into(),
                            results: Vec::new(),
                        },
                        titled("Searched the web for", "serde flatten", false, StepTally::Web, 1),
                    ),
                    step(
                        "image",
                        ItemBody::Image {
                            description: "A screenshot".into(),
                            available: true,
                        },
                        titled("Viewed", "A screenshot", false, StepTally::Image, 1),
                    ),
                ],
                appends: Vec::new(),
            }))),
        ),
        (
            "welcome terminal history",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.2.20".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                service: None,
                now: None,
                features: vec![Feature::ConversationDetails, Feature::TerminalHistory],
                push: None,
                withheld: Vec::new(),
            })),
        ),
        (
            "event terminal_screen with rows above it",
            event(Event::TerminalScreen(TerminalScreen {
                session: session(),
                activity: Activity::Idle,
                last_output_at: Some(1_700_000_000_000),
                columns: 80,
                rows: 1,
                lines: vec!["  3 passed".into()],
                clipped: false,
                earlier: true,
            })),
        ),
        (
            "terminal.history",
            request(
                67,
                Call::ReadTerminalHistory {
                    session: session(),
                    above: None,
                },
            ),
        ),
        (
            "terminal.history above",
            request(
                68,
                Call::ReadTerminalHistory {
                    session: session(),
                    above: Some("412-80-8-9f86d081884c7d65".into()),
                },
            ),
        ),
        (
            "ok terminal history",
            server(ServerLine::Ok {
                id: 68,
                reply: Reply {
                    history: Some(Box::new(TerminalHistory {
                        columns: 80,
                        lines: vec!["Running tests".into(), "".into()],
                        above: Some("412-80-8-9f86d081884c7d65".into()),
                    })),
                    ..Reply::default()
                },
            }),
        ),
        (
            "welcome work",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.2.20".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                service: None,
                now: None,
                features: vec![Feature::ConversationDetails, Feature::Work],
                push: None,
                withheld: Vec::new(),
            })),
        ),
        ("work.watch", request(70, Call::WatchWork {})),
        ("work.unwatch", request(71, Call::UnwatchWork {})),
        (
            "work.pull_request",
            request(
                72,
                Call::ReadPullRequest {
                    item: "5f0c6b7e5a108d4f2a8e3c554b8e9d2a".into(),
                },
            ),
        ),
        (
            "work.changes",
            request(
                73,
                Call::ReadWorkChanges {
                    item: "5f0c6b7e5a108d4f2a8e3c554b8e9d2a".into(),
                    range: None,
                },
            ),
        ),
        (
            "work.changes of a range",
            request(
                74,
                Call::ReadWorkChanges {
                    item: "5f0c6b7e5a108d4f2a8e3c554b8e9d2a".into(),
                    range: Some(work_range()),
                },
            ),
        ),
        (
            "work.file",
            request(
                75,
                Call::ReadWorkFile {
                    item: "5f0c6b7e5a108d4f2a8e3c554b8e9d2a".into(),
                    path: "src/totals.rs".into(),
                    from: Some("src/sum.rs".into()),
                    range: Some(work_range()),
                    cursor: Some("9d2a1f0c6b7e5a10:65536".into()),
                },
            ),
        ),
        (
            "work.file uncommitted",
            request(
                76,
                Call::ReadWorkFile {
                    item: "5f0c6b7e5a108d4f2a8e3c554b8e9d2a".into(),
                    path: "src/totals.rs".into(),
                    from: None,
                    range: None,
                    cursor: None,
                },
            ),
        ),
        (
            "ok pull request",
            server(ServerLine::Ok {
                id: 72,
                reply: Reply {
                    pull_request: Some(Box::new(PullRequestPage {
                        number: 12,
                        url: "https://github.com/acme/shop/pull/12".into(),
                        title: "Total invoices by currency".into(),
                        body: "Invoices in two currencies no longer add up as one.".into(),
                        state: PullRequestState::Open,
                        draft: true,
                        conflicts: true,
                        review: Some(ReviewState::ChangesRequested),
                        author: Some("ada".into()),
                        head: "invoice-totals".into(),
                        base: "main".into(),
                        range: Some(work_range()),
                        checks: vec![
                            Check {
                                name: "test".into(),
                                workflow: Some("CI".into()),
                                state: CheckState::Failed,
                                url: Some("https://github.com/acme/shop/actions/runs/1".into()),
                            },
                            Check {
                                name: "deploy".into(),
                                workflow: None,
                                state: CheckState::Pending,
                                url: None,
                            },
                        ],
                    })),
                    ..Default::default()
                },
            }),
        ),
        (
            "ok pull request with nothing to say",
            server(ServerLine::Ok {
                id: 72,
                reply: Reply {
                    pull_request: Some(Box::new(PullRequestPage {
                        number: 13,
                        url: "https://github.com/acme/shop/pull/13".into(),
                        title: "Name the totals".into(),
                        body: String::new(),
                        state: PullRequestState::Merged,
                        draft: false,
                        conflicts: false,
                        review: None,
                        author: None,
                        head: "names".into(),
                        base: "main".into(),
                        range: None,
                        checks: Vec::new(),
                    })),
                    ..Default::default()
                },
            }),
        ),
        (
            "ok changes",
            server(ServerLine::Ok {
                id: 73,
                reply: Reply {
                    changes: Some(Box::new(WorkChanges {
                        range: Some(work_range()),
                        commits: vec![WorkCommit {
                            id: "b".repeat(40),
                            subject: "Total invoices by currency".into(),
                            body: "Adding them as one was wrong.".into(),
                            author: "Ada".into(),
                            at: 1700000000000,
                        }],
                        more_commits: true,
                        files: vec![FileChange {
                            path: "src/totals.rs".into(),
                            change: ChangeKind::Renamed,
                            from: Some("src/sum.rs".into()),
                            added_lines: 14,
                            removed_lines: 3,
                            preview: Vec::new(),
                        }],
                        uncommitted: vec![FileChange {
                            path: "notes.md".into(),
                            change: ChangeKind::Added,
                            from: None,
                            added_lines: 2,
                            removed_lines: 0,
                            preview: Vec::new(),
                        }],
                        more_files: 40,
                        more_uncommitted: None,
                    })),
                    ..Default::default()
                },
            }),
        ),
        (
            "ok changes with more not committed",
            server(ServerLine::Ok {
                id: 73,
                reply: Reply {
                    changes: Some(Box::new(WorkChanges {
                        uncommitted: vec![FileChange {
                            path: "notes.md".into(),
                            change: ChangeKind::Added,
                            from: None,
                            added_lines: 2,
                            removed_lines: 0,
                            preview: Vec::new(),
                        }],
                        more_files: 243,
                        more_uncommitted: Some(203),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
            }),
        ),
        (
            "ok changes with none",
            server(ServerLine::Ok {
                id: 73,
                reply: Reply {
                    changes: Some(Box::default()),
                    ..Default::default()
                },
            }),
        ),
        (
            "ok page note",
            server(ServerLine::Ok {
                id: 75,
                reply: Reply {
                    page: Some(Box::new(DetailPage {
                        body: DetailBody::Note {
                            text: "This file isn't text.".into(),
                        },
                        next: None,
                    })),
                    ..Default::default()
                },
            }),
        ),
        (
            "event work",
            event(Event::Work(Work {
                projects: vec![
                    WorkProject {
                        id: "/home/person/shop/.git".into(),
                        name: "shop".into(),
                        reading: true,
                        problem: None,
                    },
                    WorkProject {
                        id: "/home/person/site/.git".into(),
                        name: "site".into(),
                        reading: false,
                        problem: Some("Couldn't read its pull requests: no network".into()),
                    },
                ],
                items: vec![
                    WorkItem {
                        id: "5f0c6b7e5a108d4f2a8e3c554b8e9d2a".into(),
                        project: "/home/person/shop/.git".into(),
                        title: "Total invoices by currency".into(),
                        summary: Some(
                            "Invoices in two currencies no longer add up as one.".into(),
                        ),
                        branch: Some("invoice-totals".into()),
                        pull_request: Some(WorkPullRequest {
                            number: 12,
                            url: "https://github.com/acme/shop/pull/12".into(),
                            state: PullRequestState::Open,
                            draft: true,
                            review: Some(ReviewState::Required),
                            checks: Some(CheckCounts {
                                passed: 3,
                                failed: 1,
                                pending: 2,
                                cancelled: 1,
                                skipped: 4,
                            }),
                            conflicts: true,
                            updated_at: Some(1700000041000),
                        }),
                        size: Some(WorkSize {
                            added_lines: 14,
                            removed_lines: 3,
                            files: 1,
                        }),
                        uncommitted: 1,
                        unpushed: true,
                        touched_at: Some(1700000040000),
                        stale: true,
                        sessions: vec![session()],
                        sent_back: None,
                        next_step: None,
                    },
                    WorkItem {
                        id: "0c6b7e5a108d4f2a8e3c554b8e9d2a5f".into(),
                        project: "/home/person/shop/.git".into(),
                        title: "names".into(),
                        summary: None,
                        branch: None,
                        pull_request: Some(WorkPullRequest {
                            number: 13,
                            url: "https://github.com/acme/shop/pull/13".into(),
                            state: PullRequestState::Open,
                            draft: false,
                            review: Some(ReviewState::Approved),
                            checks: None,
                            conflicts: false,
                            updated_at: None,
                        }),
                        size: None,
                        uncommitted: 0,
                        unpushed: false,
                        touched_at: None,
                        stale: false,
                        sessions: Vec::new(),
                        sent_back: None,
                        next_step: None,
                    },
                ],
            })),
        ),
        (
            "event work sent back",
            event(Event::Work(Work {
                projects: Vec::new(),
                items: vec![WorkItem {
                    id: "5f0c6b7e5a108d4f2a8e3c554b8e9d2a".into(),
                    project: "/home/person/shop/.git".into(),
                    title: "Total invoices by currency".into(),
                    summary: None,
                    branch: None,
                    pull_request: None,
                    size: None,
                    uncommitted: 0,
                    unpushed: false,
                    touched_at: None,
                    stale: false,
                    sessions: Vec::new(),
                    sent_back: Some(SentBack {
                        text: "Needs you: its agent is closed".into(),
                        needs_you: true,
                    }),
                    next_step: None,
                }],
            })),
        ),
        (
            "event work next step",
            event(Event::Work(Work {
                projects: Vec::new(),
                items: vec![WorkItem {
                    id: "5f0c6b7e5a108d4f2a8e3c554b8e9d2a".into(),
                    project: "/home/person/shop/.git".into(),
                    title: "Total invoices by currency".into(),
                    summary: None,
                    branch: None,
                    pull_request: None,
                    size: None,
                    uncommitted: 0,
                    unpushed: false,
                    touched_at: None,
                    stale: false,
                    sessions: Vec::new(),
                    sent_back: None,
                    next_step: Some(NextStep {
                        group: NextStepGroup::UnderWay,
                        reason: Some("Waits for a review".into()),
                    }),
                }],
            })),
        ),
        (
            "welcome publish withheld",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.3.4".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                service: None,
                now: None,
                features: vec![Feature::ConversationDetails, Feature::Work],
                push: None,
                withheld: vec![Feature::StartWork, Feature::Publish],
            })),
        ),
        (
            "work.next",
            request(
                80,
                Call::ReadWorkNext {
                    item: "5f0c6b7e5a108d4f2a8e3c554b8e9d2a".into(),
                },
            ),
        ),
        (
            "work.commit",
            request(
                81,
                Call::CommitWork {
                    item: "5f0c6b7e5a108d4f2a8e3c554b8e9d2a".into(),
                    seen: "9d2a1f0c6b7e5a10".into(),
                    message: "Total invoices by currency".into(),
                    staged_only: false,
                },
            ),
        ),
        (
            "work.commit of what is staged",
            request(
                82,
                Call::CommitWork {
                    item: "5f0c6b7e5a108d4f2a8e3c554b8e9d2a".into(),
                    seen: "9d2a1f0c6b7e5a10".into(),
                    message: "Total invoices by currency".into(),
                    staged_only: true,
                },
            ),
        ),
        (
            "work.push",
            request(
                83,
                Call::PushWork {
                    item: "5f0c6b7e5a108d4f2a8e3c554b8e9d2a".into(),
                    seen: "9d2a1f0c6b7e5a10".into(),
                },
            ),
        ),
        (
            "work.open_pull_request",
            request(
                84,
                Call::OpenPullRequest {
                    item: "5f0c6b7e5a108d4f2a8e3c554b8e9d2a".into(),
                    seen: "9d2a1f0c6b7e5a10".into(),
                    title: "Total invoices by currency".into(),
                    body: "Adding them as one was wrong.".into(),
                    draft: true,
                },
            ),
        ),
        (
            "ok work next",
            server(ServerLine::Ok {
                id: 80,
                reply: Reply {
                    next: Some(Box::new(WorkNext {
                        commit: Some(CommitOffer {
                            seen: "9d2a1f0c6b7e5a10".into(),
                            branch: "invoice-totals".into(),
                            files: vec![FileChange {
                                path: "src/totals.rs".into(),
                                change: ChangeKind::Updated,
                                from: None,
                                added_lines: 14,
                                removed_lines: 3,
                                preview: Vec::new(),
                            }],
                            more_files: 2,
                            staged: vec![FileChange {
                                path: "src/totals.rs".into(),
                                change: ChangeKind::Updated,
                                from: None,
                                added_lines: 14,
                                removed_lines: 3,
                                preview: Vec::new(),
                            }],
                            first_staged: None,
                        }),
                        push: Some(PushOffer {
                            seen: "1f0c6b7e5a109d2a".into(),
                            branch: "invoice-totals".into(),
                            commits: vec![WorkCommit {
                                id: "b".repeat(40),
                                subject: "Total invoices by currency".into(),
                                body: String::new(),
                                author: "Ada".into(),
                                at: 1700000000000,
                            }],
                            more_commits: true,
                            earlier_commits: None,
                            remote: "origin".into(),
                            address: "github.com/acme/shop".into(),
                            remote_branch: "invoice-totals".into(),
                            creates: true,
                        }),
                        pull_request: Some(PullRequestOffer {
                            seen: "6b7e5a109d2a1f0c".into(),
                            repository: "github.com/acme/shop".into(),
                            base: "main".into(),
                            head: "invoice-totals".into(),
                            title: "Total invoices by currency".into(),
                            body: "Adding them as one was wrong.".into(),
                        }),
                        blocked: Some("The project has no remote to push to.".into()),
                    })),
                    ..Default::default()
                },
            }),
        ),
        (
            "ok work next with many staged",
            server(ServerLine::Ok {
                id: 80,
                reply: Reply {
                    next: Some(Box::new(WorkNext {
                        commit: Some(CommitOffer {
                            seen: "9d2a1f0c6b7e5a10".into(),
                            branch: "invoice-totals".into(),
                            files: vec![FileChange {
                                path: "src/totals.rs".into(),
                                change: ChangeKind::Updated,
                                from: None,
                                added_lines: 14,
                                removed_lines: 3,
                                preview: Vec::new(),
                            }],
                            more_files: 1500,
                            first_staged: Some(FirstStaged {
                                files: vec![FileChange {
                                    path: "src/totals.rs".into(),
                                    change: ChangeKind::Updated,
                                    from: None,
                                    added_lines: 14,
                                    removed_lines: 3,
                                    preview: Vec::new(),
                                }],
                                more_files: 1200,
                            }),
                            ..Default::default()
                        }),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
            }),
        ),
        (
            "ok work next with a long push",
            server(ServerLine::Ok {
                id: 80,
                reply: Reply {
                    next: Some(Box::new(WorkNext {
                        push: Some(PushOffer {
                            seen: "1f0c6b7e5a109d2a".into(),
                            branch: "invoice-totals".into(),
                            commits: vec![WorkCommit {
                                id: "b".repeat(40),
                                subject: "Total invoices by currency".into(),
                                body: String::new(),
                                author: "Ada".into(),
                                at: 1700000000000,
                            }],
                            more_commits: true,
                            earlier_commits: Some(12),
                            remote: "fork".into(),
                            address: "github.com/ada/shop".into(),
                            remote_branch: "invoice-totals".into(),
                            creates: true,
                        }),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
            }),
        ),
        (
            "ok work next with nothing",
            server(ServerLine::Ok {
                id: 80,
                reply: Reply {
                    next: Some(Box::default()),
                    ..Default::default()
                },
            }),
        ),
        (
            "ok work done",
            server(ServerLine::Ok {
                id: 84,
                reply: Reply {
                    done: Some(Box::new(WorkDone {
                        text: "Opened pull request #12.".into(),
                        url: Some("https://github.com/acme/shop/pull/12".into()),
                    })),
                    ..Default::default()
                },
            }),
        ),
        (
            "welcome merge withheld",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.3.5".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                service: None,
                now: None,
                features: vec![Feature::ConversationDetails, Feature::Work],
                push: None,
                withheld: vec![Feature::Merge],
            })),
        ),
        (
            "welcome merge",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.3.5".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                service: None,
                now: None,
                features: vec![
                    Feature::ConversationDetails,
                    Feature::Work,
                    Feature::Merge,
                ],
                push: None,
                withheld: Vec::new(),
            })),
        ),
        (
            "work.merge_question",
            request(
                85,
                Call::AskMerge {
                    item: "5f0c6b7e5a108d4f2a8e3c554b8e9d2a".into(),
                    shown: Some("a".repeat(40)),
                },
            ),
        ),
        (
            "work.merge",
            request(
                86,
                Call::MergePullRequest {
                    item: "5f0c6b7e5a108d4f2a8e3c554b8e9d2a".into(),
                    seen: "9d2a1f0c6b7e5a10".into(),
                    message: Some(MergeWords {
                        title: "Total invoices by currency (#12)".into(),
                        body: "Adding them as one was wrong.".into(),
                    }),
                    anyway: true,
                },
            ),
        ),
        (
            "work.merge without a commit of its own",
            request(
                86,
                Call::MergePullRequest {
                    item: "5f0c6b7e5a108d4f2a8e3c554b8e9d2a".into(),
                    seen: "9d2a1f0c6b7e5a10".into(),
                    message: None,
                    anyway: false,
                },
            ),
        ),
        (
            "ok work merge question",
            server(ServerLine::Ok {
                id: 85,
                reply: Reply {
                    merge: Some(Box::new(MergeOffer {
                        seen: Some("9d2a1f0c6b7e5a10".into()),
                        number: 12,
                        title: "Total invoices by currency".into(),
                        repository: "acme/shop".into(),
                        head: "invoice-totals".into(),
                        base: "main".into(),
                        commit: "b".repeat(40),
                        verb: "Squash and merge".into(),
                        message: Some(MergeWords {
                            title: "Total invoices by currency (#12)".into(),
                            body: "Adding them as one was wrong.".into(),
                        }),
                        left_out: vec!["Assisted-by: GPT-5".into()],
                        against: vec!["1 check is still running: test".into()],
                        ..Default::default()
                    })),
                    ..Default::default()
                },
            }),
        ),
        (
            "ok work merge question held",
            server(ServerLine::Ok {
                id: 85,
                reply: Reply {
                    merge: Some(Box::new(MergeOffer {
                        number: 12,
                        title: "Total invoices by currency".into(),
                        repository: "acme/shop".into(),
                        head: "invoice-totals".into(),
                        base: "main".into(),
                        commit: "b".repeat(40),
                        verb: "Merge".into(),
                        held: Some("It's already merged.".into()),
                        again: true,
                        merged: true,
                        ..Default::default()
                    })),
                    ..Default::default()
                },
            }),
        ),
        (
            "welcome steward",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.3.5".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                service: None,
                now: None,
                features: vec![
                    Feature::ConversationDetails,
                    Feature::StartWork,
                    Feature::Work,
                    Feature::Steward,
                ],
                push: None,
                withheld: Vec::new(),
            })),
        ),
        (
            "work.stewarding",
            request(
                87,
                Call::ReadStewarding {
                    item: "5f0c6b7e5a108d4f2a8e3c554b8e9d2a".into(),
                },
            ),
        ),
        (
            "work.steward",
            request(
                87,
                Call::StewardWork {
                    item: "5f0c6b7e5a108d4f2a8e3c554b8e9d2a".into(),
                },
            ),
        ),
        (
            "work.unsteward",
            request(
                87,
                Call::UnstewardWork {
                    item: "5f0c6b7e5a108d4f2a8e3c554b8e9d2a".into(),
                },
            ),
        ),
        (
            "ok work stewarding",
            server(ServerLine::Ok {
                id: 87,
                reply: Reply {
                    stewarding: Some(Box::new(Stewarding {
                        state: Some(StewardState::Queued),
                        text: "Steward: Queued 2".into(),
                        notes: vec!["“Nightly” takes it when its turn comes".into()],
                        can_mark: false,
                        can_remove: true,
                    })),
                    ..Default::default()
                },
            }),
        ),
        (
            "ok work stewarding of one not in the queue",
            server(ServerLine::Ok {
                id: 87,
                reply: Reply {
                    stewarding: Some(Box::new(Stewarding {
                        can_mark: true,
                        ..Default::default()
                    })),
                    ..Default::default()
                },
            }),
        ),
        (
            "welcome history",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.2.21".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                service: None,
                now: None,
                features: vec![Feature::ConversationDetails, Feature::History],
                push: None,
                withheld: Vec::new(),
            })),
        ),
        (
            "history.search",
            request(
                69,
                Call::SearchHistory {
                    query: "invoice rounding".into(),
                    project: Some("/work/shop/.git".into()),
                    from: 30,
                },
            ),
        ),
        (
            "history.search newest",
            request(
                70,
                Call::SearchHistory {
                    query: String::new(),
                    project: None,
                    from: 0,
                },
            ),
        ),
        (
            "error history.resume start failed",
            server(ServerLine::Error {
                id: Some(72),
                error: Error {
                    code: ErrorCode::StartFailed,
                    message: "The agent couldn't start: Claude Code isn't signed in.".into(),
                    open_url: None,
                },
            }),
        ),
        (
            "ok saved conversations",
            server(ServerLine::Ok {
                id: 69,
                reply: Reply {
                    saved: Some(Box::new(SavedConversations {
                        conversations: vec![
                            SavedConversation {
                                id: "claude/system:f0e49307-af96-4edd-b23f-60b185fe4fea".into(),
                                provider: "claude".into(),
                                provider_label: "Claude Code".into(),
                                title: "Fix the invoice totals".into(),
                                project: "shop".into(),
                                project_id: "/work/shop/.git".into(),
                                worktree: Some("fix/totals".into()),
                                branch: Some("fix/totals".into()),
                                updated_at: 1_700_000_000_000,
                                messages: 24,
                                model: Some("Opus 5.6".into()),
                                last_prompt: Some("Does it round half up?".into()),
                                last_reply: Some("It does now, in both places.".into()),
                                passage: Some("…the invoice rounding differs by a cent".into()),
                                session: Some(session()),
                                unavailable: None,
                            },
                            SavedConversation {
                                id: "codex/system:0199a1b2-7c3d-7e4f-8a5b-6c7d8e9f0a1b".into(),
                                provider: "codex".into(),
                                provider_label: "Codex".into(),
                                title: "Invoice rounding".into(),
                                project: "shop".into(),
                                project_id: "/work/shop/.git".into(),
                                worktree: None,
                                branch: None,
                                updated_at: 1_690_000_000_000,
                                messages: 2,
                                model: None,
                                last_prompt: None,
                                last_reply: None,
                                passage: None,
                                session: None,
                                unavailable: Some(
                                    "Its folder no longer exists. Restore the folder to resume it.".into(),
                                ),
                            },
                        ],
                        more: true,
                        reading: true,
                        unsearched: None,
                    })),
                    ..Reply::default()
                },
            }),
        ),
        (
            "ok saved conversations while what was said is read",
            server(ServerLine::Ok {
                id: 69,
                reply: Reply {
                    saved: Some(Box::new(SavedConversations {
                        unsearched: Some(Unsearched::Reading),
                        ..SavedConversations::default()
                    })),
                    ..Reply::default()
                },
            }),
        ),
        (
            "history.reopen",
            request(71, Call::ReopenConversation { session: session() }),
        ),
        (
            "history.resume",
            request(
                72,
                Call::ResumeConversation {
                    conversation: "claude/system:f0e49307-af96-4edd-b23f-60b185fe4fea".into(),
                    prompt: "Now round the shipping too.".into(),
                    idempotency_key: "c3e9a1f4-5b7d-4e2a-9f80-1d6b3a5c7e95".into(),
                },
            ),
        ),
        (
            "welcome usage",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.2.21".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                service: None,
                now: None,
                features: vec![
                    Feature::ConversationDetails,
                    Feature::Usage,
                    Feature::LimitWaits,
                ],
                push: None,
                withheld: Vec::new(),
            })),
        ),
        ("accounts.read", request(76, Call::ReadAccounts {})),
        (
            "limit.read",
            request(77, Call::ReadLimitWait { session: session() }),
        ),
        (
            "limit.change",
            request(
                78,
                Call::ChangeLimitWait {
                    session: session(),
                    change: LimitWaitChange::Start,
                },
            ),
        ),
        (
            "ok accounts",
            server(ServerLine::Ok {
                id: 76,
                reply: Reply {
                    accounts: Some(Box::new(Accounts {
                        read_at: 1_700_000_000_000,
                        revision: None,
                        providers: vec![
                            AccountProvider {
                                id: "claude".into(),
                                label: "Claude Code".into(),
                                automatic: false,
                                unreported: false,
                                shells: false,
                                accounts: vec![
                                    AccountUsage {
                                        id: None,
                                        login: None,
                                        name: "Work".into(),
                                        plan: Some("Max 20x".into()),
                                        default: true,
                                        state: AccountState::Limited,
                                        detail: None,
                                        back_at: Some(1_700_009_000_000),
                                        observed_at: Some(1_699_999_880_000),
                                        stale: true,
                                        windows: vec![
                                            UsageWindow {
                                                label: "5-hour".into(),
                                                left_percent: 0,
                                                resets_at: Some(1_700_009_000_000),
                                                refilled: false,
                                            },
                                            UsageWindow {
                                                label: "Weekly".into(),
                                                left_percent: 41,
                                                resets_at: Some(1_699_999_990_000),
                                                refilled: true,
                                            },
                                        ],
                                        extra: Some("$4.20 of $50 used".into()),
                                    },
                                    AccountUsage {
                                        id: None,
                                        login: None,
                                        name: "person@example.com".into(),
                                        plan: None,
                                        default: false,
                                        state: AccountState::SignedOut,
                                        detail: None,
                                        back_at: None,
                                        observed_at: Some(1_699_999_880_000),
                                        stale: false,
                                        windows: Vec::new(),
                                        extra: None,
                                    },
                                ],
                            },
                            AccountProvider {
                                id: "muse".into(),
                                label: "Muse".into(),
                                automatic: true,
                                unreported: true,
                                shells: false,
                                accounts: vec![AccountUsage {
                                    id: None,
                                    login: None,
                                    name: "Muse's own login".into(),
                                    plan: None,
                                    default: false,
                                    state: AccountState::Unavailable,
                                    detail: Some("Muse didn't answer in time".into()),
                                    back_at: None,
                                    observed_at: None,
                                    stale: false,
                                    windows: Vec::new(),
                                    extra: None,
                                }],
                            },
                        ],
                    })),
                    ..Reply::default()
                },
            }),
        ),
        (
            "welcome account default",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.4.0".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                service: None,
                now: None,
                features: vec![
                    Feature::ConversationDetails,
                    Feature::Usage,
                    Feature::AccountDefault,
                ],
                push: None,
                withheld: Vec::new(),
            })),
        ),
        (
            "welcome with its clock",
            server(ServerLine::Welcome(Welcome {
                computers: Vec::new(),
                api: 1,
                server_version: "0.4.0".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                service: None,
                now: Some(1_700_000_000_000),
                features: vec![Feature::ConversationDetails],
                push: None,
                withheld: Vec::new(),
            })),
        ),
        (
            "welcome with introduced computers",
            server(ServerLine::Welcome(Welcome {
                computers: vec![IntroducedComputer {
                    name: "laptop".into(),
                    user: "person".into(),
                    port: 22,
                    host_key: "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
                    hosts: vec!["laptop.example.ts.net".into(), "192.0.2.7".into()],
                }],
                api: 1,
                server_version: "0.4.0".into(),
                host: Some("desktop".into()),
                conversation_details: true,
                service: None,
                now: None,
                features: vec![Feature::ConversationDetails],
                push: None,
                withheld: Vec::new(),
            })),
        ),
        (
            "accounts.set_default",
            request(
                96,
                Call::SetDefaultAccount {
                    provider: "codex".into(),
                    account: Some("codex/6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a46".into()),
                    login: None,
                    revision: 12,
                },
            ),
        ),
        (
            "accounts.set_default to automatic",
            request(
                96,
                Call::SetDefaultAccount {
                    provider: "codex".into(),
                    account: None,
                    login: None,
                    revision: 12,
                },
            ),
        ),
        (
            "accounts.set_default of a login",
            request(
                96,
                Call::SetDefaultAccount {
                    provider: "claude".into(),
                    account: Some("claude/system".into()),
                    login: Some("3f9a1c0be27d45688c1d0e5f7a2b9364".into()),
                    revision: 12,
                },
            ),
        ),
        (
            "ok accounts with a login",
            server(ServerLine::Ok {
                id: 96,
                reply: Reply {
                    accounts: Some(Box::new(Accounts {
                        read_at: 1_700_000_000_000,
                        revision: Some(12),
                        providers: vec![AccountProvider {
                            id: "claude".into(),
                            label: "Claude Code".into(),
                            automatic: true,
                            unreported: false,
                            shells: true,
                            accounts: vec![AccountUsage {
                                id: Some("claude/system".into()),
                                login: Some("3f9a1c0be27d45688c1d0e5f7a2b9364".into()),
                                name: "person@example.com".into(),
                                plan: None,
                                default: false,
                                state: AccountState::Unread,
                                detail: None,
                                back_at: None,
                                observed_at: None,
                                stale: false,
                                windows: Vec::new(),
                                extra: None,
                            }],
                        }],
                    })),
                    ..Reply::default()
                },
            }),
        ),
        (
            "ok accounts with a default chosen",
            server(ServerLine::Ok {
                id: 96,
                reply: Reply {
                    accounts: Some(Box::new(Accounts {
                        read_at: 1_700_000_000_000,
                        revision: Some(13),
                        providers: vec![AccountProvider {
                            id: "codex".into(),
                            label: "Codex".into(),
                            automatic: false,
                            unreported: false,
                            shells: true,
                            accounts: vec![AccountUsage {
                                id: Some("codex/6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a46".into()),
                                login: None,
                                name: "Work".into(),
                                plan: None,
                                default: true,
                                state: AccountState::Unread,
                                detail: None,
                                back_at: None,
                                observed_at: None,
                                stale: false,
                                windows: Vec::new(),
                                extra: None,
                            }],
                        }],
                    })),
                    ..Reply::default()
                },
            }),
        ),
        (
            "ok limit",
            server(ServerLine::Ok {
                id: 77,
                reply: Reply {
                    limit: Some(Box::new(LimitWait {
                        state: LimitWaitState::Ended,
                        until: Some(1_700_009_000_000),
                        back: false,
                        own: false,
                        account: Some("Work".into()),
                        all_out: false,
                    })),
                    ..Reply::default()
                },
            }),
        ),
        (
            "ok limit of its own account",
            server(ServerLine::Ok {
                id: 77,
                reply: Reply {
                    limit: Some(Box::new(LimitWait {
                        state: LimitWaitState::Overdue,
                        until: Some(1_699_900_000_000),
                        back: true,
                        own: true,
                        account: None,
                        all_out: false,
                    })),
                    ..Reply::default()
                },
            }),
        ),
        (
            "ok limit of every account",
            server(ServerLine::Ok {
                id: 77,
                reply: Reply {
                    limit: Some(Box::new(LimitWait {
                        state: LimitWaitState::Waiting,
                        until: None,
                        back: false,
                        own: false,
                        account: None,
                        all_out: true,
                    })),
                    ..Reply::default()
                },
            }),
        ),
        (
            "event sessions out of usage",
            event(Event::Sessions(Sessions {
                sessions: vec![Session {
                    id: session(),
                    lineage: session(),
                    surface: Surface::Chat,
                    provider: Some("claude".into()),
                    provider_label: Some("Claude Code".into()),
                    title: Some("Fix the invoice totals".into()),
                    project: Some("shop".into()),
                    project_id: None,
                    channel: None,
                    worktree: None,
                    directory: Some("/home/person/shop".into()),
                    activity: Activity::Idle,
                    waiting_for: None,
                    background: None,
                    standing: None,
                    request: None,
                    exited: false,
                    failure: Some("Claude session limit reached".into()),
                    limit: Some(SessionLimit {
                        resets_at: Some(1_700_009_000_000),
                        reset: Some("3am (UTC)".into()),
                        goes_on: false,
                    }),
                    active_at: Some(1_700_000_000_000),
                    agent: None,
                    watchable: true,
                    terminal_watchable: false,
                    saved_request: None,
                }],
                projects: None,
            })),
        ),
        (
            "event sessions waiting for usage",
            event(Event::Sessions(Sessions {
                sessions: vec![Session {
                    id: session(),
                    lineage: session(),
                    surface: Surface::Chat,
                    provider: Some("claude".into()),
                    provider_label: Some("Claude Code".into()),
                    title: Some("Fix the invoice totals".into()),
                    project: Some("shop".into()),
                    project_id: None,
                    channel: None,
                    worktree: None,
                    directory: Some("/home/person/shop".into()),
                    activity: Activity::Idle,
                    waiting_for: None,
                    background: None,
                    standing: Some(Standing::Limited),
                    request: None,
                    exited: false,
                    failure: Some("Claude session limit reached".into()),
                    limit: Some(SessionLimit {
                        resets_at: Some(1_700_009_000_000),
                        reset: None,
                        goes_on: true,
                    }),
                    active_at: Some(1_700_000_000_000),
                    agent: None,
                    watchable: true,
                    terminal_watchable: false,
                    saved_request: None,
                }],
                projects: None,
            })),
        ),
        (
            "event computers",
            event(Event::Computers {
                computers: vec![IntroducedComputer {
                    name: "laptop".into(),
                    user: "person".into(),
                    port: 22,
                    host_key: "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
                    hosts: vec!["laptop.example.ts.net".into(), "192.0.2.7".into()],
                }],
            }),
        ),
        (
            "event closing",
            event(Event::Closing {
                message: "The computer's cagents daemon is stopping.".into(),
            }),
        ),
        (
            "event conversation last active",
            event(Event::Conversation(Box::new(ConversationUpdate {
                catalog: None,
                session: session(),
                reset: false,
                read_checkpoint: None,
                state: ConversationState {
                    activity: Activity::Idle,
                    busy: false,
                    error: None,
                    requests: Vec::new(),
                    queued: Vec::new(),
                    finished: None,
                    last_active: Some(1_700_000_000_000),
                    ..state()
                },
                order: None,
                items: Vec::new(),
                appends: Vec::new(),
            }))),
        ),
        (
            "event conversation repeated dated model",
            event(Event::Conversation(Box::new(ConversationUpdate {
                catalog: Some(Catalog {
                    models: vec![
                        ModelChoice {
                            id: "anthropic/claude-opus-4-5".into(),
                            label: "Claude Opus 4.5".into(),
                            reasoning: vec!["low".into(), "high".into()],
                            default_reasoning: None,
                            repeats: None,
                        },
                        ModelChoice {
                            id: "anthropic/claude-opus-4-5-20251101".into(),
                            label: "Claude Opus 4.5".into(),
                            reasoning: vec!["low".into(), "high".into()],
                            default_reasoning: None,
                            repeats: Some("anthropic/claude-opus-4-5".into()),
                        },
                    ],
                    permission_modes: Vec::new(),
                    commands: Vec::new(),
                    skills: Vec::new(),
                }),
                session: session(),
                reset: true,
                read_checkpoint: None,
                state: ConversationState {
                    activity: Activity::Idle,
                    busy: false,
                    error: None,
                    requests: Vec::new(),
                    queued: Vec::new(),
                    finished: None,
                    model: Some("anthropic/claude-opus-4-5-20251101".into()),
                    ..state()
                },
                order: None,
                items: Vec::new(),
                appends: Vec::new(),
            }))),
        ),
    ])
}

struct Recording {
    name: String,
    direction: Direction,
    message: Value,
}

fn recordings() -> Vec<Recording> {
    let text = std::fs::read_to_string(recordings_path()).unwrap_or_default();
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let value: Value = serde_json::from_str(line).expect("a recording is JSON");
            Recording {
                name: value["name"].as_str().expect("named").to_owned(),
                direction: match value["direction"].as_str() {
                    Some("client") => Direction::Client,
                    Some("server") => Direction::Server,
                    other => panic!("unknown direction {other:?}"),
                },
                message: value["message"].clone(),
            }
        })
        .collect()
}

/// Whether `current` says everything `recorded` said. Objects may have
/// gained fields; nothing else may differ.
fn says_at_least(recorded: &Value, current: &Value, path: &str) -> Result<(), String> {
    match (recorded, current) {
        (Value::Object(recorded), Value::Object(current)) => {
            for (key, value) in recorded {
                let inner = format!("{path}.{key}");
                let Some(now) = current.get(key) else {
                    return Err(format!("{inner} is no longer sent"));
                };
                says_at_least(value, now, &inner)?;
            }
            Ok(())
        }
        (Value::Array(recorded), Value::Array(current)) => {
            if recorded.len() != current.len() {
                return Err(format!("{path} changed length"));
            }
            recorded
                .iter()
                .zip(current)
                .enumerate()
                .try_for_each(|(index, (recorded, current))| {
                    says_at_least(recorded, current, &format!("{path}[{index}]"))
                })
        }
        (recorded, current) if recorded == current => Ok(()),
        (recorded, current) => Err(format!("{path} was {recorded} and is now {current}")),
    }
}

#[test]
fn every_recorded_message_still_decodes_and_says_the_same() {
    let recordings = recordings();
    assert!(
        !recordings.is_empty(),
        "no recordings at {}",
        recordings_path().display()
    );
    for recording in recordings {
        let current = recording
            .direction
            .round_trip(&recording.message)
            .unwrap_or_else(|error| panic!("{} no longer decodes: {error}", recording.name));
        if let Err(difference) = says_at_least(&recording.message, &current, "") {
            panic!("{}: {difference}", recording.name);
        }
    }
}

#[test]
fn browser_native_messaging_uses_the_mobile_contract() {
    let native: Value = serde_json::from_str(include_str!(
        "../../extensions/browser/test/fixtures/native.json"
    ))
    .unwrap();
    for name in ["hello", "list_commands", "run_command"] {
        for (direction, key) in [(Direction::Client, "request"), (Direction::Server, "reply")] {
            let message = &native[name][key];
            assert_eq!(
                direction.round_trip(message).unwrap(),
                *message,
                "{name} {key}"
            );
        }
    }
    for (name, message) in native["errors"].as_object().unwrap() {
        assert_eq!(
            Direction::Server.round_trip(message).unwrap(),
            *message,
            "{name}"
        );
    }
}

#[test]
fn every_example_is_recorded() {
    let recorded: BTreeMap<String, Recording> = recordings()
        .into_iter()
        .map(|recording| (recording.name.clone(), recording))
        .collect();
    let mut missing = Vec::new();
    for (name, (direction, message)) in examples() {
        assert_eq!(
            direction.round_trip(&message).unwrap(),
            message,
            "{name} doesn't survive a round trip"
        );
        match recorded.get(name) {
            Some(recording) => {
                assert_eq!(recording.direction, direction, "{name}");
                if let Err(difference) = says_at_least(&recording.message, &message, "") {
                    panic!("{name}: {difference}");
                }
            }
            None => missing.push((name, direction, message)),
        }
    }
    if missing.is_empty() {
        return;
    }
    let lines: String = missing
        .iter()
        .map(|(name, direction, message)| {
            json!({"name": name, "direction": direction.name(), "message": message}).to_string()
                + "\n"
        })
        .collect();
    // The build host may run this test in a copy of the checkout, so the
    // lines are also printed for appending by hand.
    if std::env::var_os(RECORD).is_some() {
        let path = recordings_path();
        let mut text = std::fs::read_to_string(&path).unwrap_or_default();
        text.push_str(&lines);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        println!("recorded in {}:\n{lines}", path.display());
        return;
    }
    panic!(
        "not recorded; append these lines to crates/mobile-api/fixtures/v1.jsonl, \
         or run with {RECORD}=1 in this checkout:\n{lines}"
    );
}

#[test]
fn a_reader_tolerates_what_a_later_version_adds() {
    let line = json!({
        "type": "event",
        "event": "sessions",
        "data": {
            "sessions": [{
                "id": "s", "lineage": "s", "surface": "hologram", "activity": "dreaming",
                "exited": false, "watchable": false, "mood": "fine"
            }],
            "page": 2
        }
    });
    let ServerLine::Event(Event::Sessions(sessions)) = serde_json::from_value(line).unwrap() else {
        panic!("a sessions event");
    };
    assert_eq!(sessions.sessions[0].surface, Surface::Unknown);
    assert_eq!(sessions.sessions[0].activity, Activity::Unknown);

    let ServerLine::Welcome(welcome) = serde_json::from_value(json!({
        "type": "welcome", "api": 1, "server_version": "9.0.0",
        "features": ["conversation_details", "teleport"]
    }))
    .unwrap() else {
        panic!("a welcome");
    };
    assert_eq!(
        welcome.features,
        [Feature::ConversationDetails, Feature::Unknown]
    );

    let saved: SavedConversations =
        serde_json::from_value(json!({"conversations": [], "unsearched": "asleep"})).unwrap();
    assert_eq!(saved.unsearched, Some(Unsearched::Unknown));

    let item: Item = serde_json::from_value(json!({
        "id": "x", "role": "narrator", "kind": "hologram", "colour": "blue"
    }))
    .unwrap();
    assert_eq!(item.role, Role::Unknown);
    assert_eq!(item.body, ItemBody::Unknown);

    // A server reads a parameter a later client adds, even to an op that
    // takes none today.
    let line: ClientLine = serde_json::from_value(json!({
        "type": "request", "id": 1, "op": "sessions.watch", "params": {"include_closed": true}
    }))
    .unwrap();
    assert_eq!(
        line,
        ClientLine::Request(Request {
            id: 1,
            call: Call::WatchSessions {}
        })
    );
    let line: ClientLine = serde_json::from_value(json!({
        "type": "request", "id": 2, "op": "conversation.send",
        "params": {"session": "s", "text": "hi", "mode": "later", "attachments": []}
    }))
    .unwrap();
    assert!(matches!(
        line,
        ClientLine::Request(Request {
            call: Call::Send {
                mode: SendMode::Unknown,
                ..
            },
            ..
        })
    ));
}
