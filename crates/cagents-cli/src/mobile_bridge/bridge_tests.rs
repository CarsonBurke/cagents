use super::*;
use std::time::Duration;

/// A pairing that allows everything the bridge serves.
const ALL: Scope = Scope {
    start_work: true,
    publish: true,
    merge: true,
};

/// A daemon of this version.
const CURRENT: Daemon = Daemon {
    answers_pending: true,
    continues_saved: true,
    limit_waits: true,
    stages_files: true,
    tells_what_was_sent: true,
    starts_attached: true,
    merges: true,
    stewards: true,
    offers_commands: true,
};

fn hello(api_min: u32, api_max: u32) -> api::Hello {
    api::Hello {
        api_min,
        api_max,
        client: api::ClientInfo {
            name: "test".into(),
            version: "0".into(),
        },
    }
}

#[test]
fn the_newest_common_api_version_is_chosen() {
    assert_eq!(negotiate(&hello(1, 1)), Some(1));
    assert_eq!(negotiate(&hello(1, 99)), Some(api::API_VERSION));
    assert_eq!(negotiate(&hello(api::API_VERSION + 1, 99)), None);
    assert_eq!(negotiate(&hello(0, 0)), None);
}

#[test]
fn a_phone_from_before_features_still_connects_and_keeps_its_details() {
    // What an installed app sends and reads: no features in its hello, and
    // only the fields it knew in the welcome.
    #[derive(serde::Deserialize)]
    struct InstalledWelcome {
        api: u32,
        #[serde(default)]
        conversation_details: bool,
    }
    let api::ClientLine::Hello(hello) = serde_json::from_str(
        r#"{"type":"hello","api_min":1,"api_max":1,"client":{"name":"cagents-android","version":"0.1.0"}}"#,
    )
    .unwrap() else {
        panic!("not a hello");
    };
    let api_version = negotiate(&hello).unwrap();
    let line = serde_json::to_value(api::ServerLine::Welcome(welcome(
        api_version,
        ALL,
        None,
        CURRENT,
    )))
    .unwrap();
    let installed: InstalledWelcome = serde_json::from_value(line.clone()).unwrap();
    assert_eq!(installed.api, 1);
    assert!(installed.conversation_details);
    assert_eq!(
        line["features"],
        serde_json::json!([
            "conversation_details",
            "sidebar",
            "typed_answers",
            "action_notes",
            "request_summaries",
            "queue_control",
            "chat_settings",
            "slash_commands",
            "start_work",
            "multiple_images",
            "step_titles",
            "terminal_history",
            "start_choices",
            "work",
            "publish",
            "usage",
            "account_default",
            "pictures",
            "merge",
            "answer_unwatched",
            "history",
            "limit_waits",
            "attach_files",
            "resume_uploads",
            "message_keys",
            "start_attachments",
            "steward",
            "start_commands",
        ])
    );
}

#[test]
fn every_advertised_feature_is_named_and_the_legacy_flag_agrees() {
    let push = api::PushKey {
        vapid: "BKey".into(),
        challenge: "Challenge".into(),
    };
    let welcome = welcome(api::API_VERSION, ALL, Some(push.clone()), CURRENT);
    assert!(welcome.features.contains(&api::Feature::PushWake));
    assert!(welcome.features.contains(&api::Feature::AnswerUnwatched));
    assert_eq!(welcome.push, Some(push));
    assert!(welcome.now.is_some());
    let bare = super::welcome(api::API_VERSION, ALL, None, Daemon::default());
    assert!(!bare.features.contains(&api::Feature::PushWake));
    // A daemon that doesn't take answers outside a conversation leaves the
    // phone answering only what it watches.
    assert!(!bare.features.contains(&api::Feature::AnswerUnwatched));
    // Nor does one that can't go on with a saved conversation offer to.
    assert!(welcome.features.contains(&api::Feature::History));
    assert!(!bare.features.contains(&api::Feature::History));
    // Nor does one that can't say how a stopped conversation goes on.
    assert!(welcome.features.contains(&api::Feature::LimitWaits));
    assert!(!bare.features.contains(&api::Feature::LimitWaits));
    // Nor is a file offered to one that wouldn't store it.
    assert!(welcome.features.contains(&api::Feature::AttachFiles));
    assert!(!bare.features.contains(&api::Feature::AttachFiles));
    assert!(!bare.features.contains(&api::Feature::ResumeUploads));
    assert!(!bare.features.contains(&api::Feature::MessageKeys));
    // Nor files with a first message to a phone that may start none.
    assert!(!bare.features.contains(&api::Feature::StartAttachments));
    // Nor the steward queue, which starts agents.
    assert!(!bare.features.contains(&api::Feature::Steward));
    // Nor the commands a new chat can begin with.
    assert!(!bare.features.contains(&api::Feature::StartCommands));
    let reader = Scope {
        start_work: false,
        ..ALL
    };
    let reading = super::welcome(api::API_VERSION, reader, None, CURRENT);
    assert!(reading.features.contains(&api::Feature::AttachFiles));
    assert!(!reading.features.contains(&api::Feature::StartAttachments));
    assert!(!reading.features.contains(&api::Feature::Steward));
    assert!(!reading.features.contains(&api::Feature::StartCommands));
    assert!(!welcome.features.contains(&api::Feature::Unknown));
    let mut unique = welcome.features.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), welcome.features.len());
    assert_eq!(
        welcome.conversation_details,
        welcome
            .features
            .contains(&api::Feature::ConversationDetails)
    );
    assert!(welcome.withheld.is_empty());
}

#[test]
fn a_phone_paired_without_start_work_is_told_it_is_withheld() {
    let follow = Scope::from(Allowed::follow());
    let welcome = welcome(api::API_VERSION, follow, None, CURRENT);
    assert!(!welcome.features.contains(&api::Feature::StartWork));
    assert!(!welcome.features.contains(&api::Feature::Pictures));
    assert_eq!(
        welcome.withheld,
        [
            api::Feature::StartWork,
            api::Feature::Publish,
            api::Feature::Merge,
            api::Feature::Pictures
        ]
    );
    let line = serde_json::to_value(api::ServerLine::Welcome(welcome)).unwrap();
    assert_eq!(
        line["withheld"],
        serde_json::json!(["start_work", "publish", "merge", "pictures"])
    );
    // One allowed when the question named only starting agents may still
    // start them, and is refused the rest by name.
    let earlier = Scope::from([Ability::StartWork].into_iter().collect::<Allowed>());
    let served = super::welcome(api::API_VERSION, earlier, None, CURRENT);
    assert!(served.features.contains(&api::Feature::StartWork));
    assert_eq!(
        served.withheld,
        [api::Feature::Publish, api::Feature::Merge]
    );
    let push = api::Call::PushWork {
        item: "item".into(),
        seen: "seen".into(),
    };
    let refused = earlier.admit(&push).unwrap_err();
    assert_eq!(refused.code, api::ErrorCode::NotAllowed);
    // Which account new work spends is only for one that may start work.
    let default = api::Call::SetDefaultAccount {
        provider: "claude".into(),
        account: None,
        login: None,
        revision: 1,
    };
    let kept_back = follow.admit(&default).unwrap_err();
    assert_eq!(kept_back.code, api::ErrorCode::NotAllowed);
    assert!(earlier.admit(&default).is_ok());
    assert!(
        refused.message.contains("commit, push"),
        "{}",
        refused.message
    );
    assert!(ALL.admit(&push).is_ok());
    // One allowed before phones could merge may push, and isn't given merging
    // unasked.
    let publishes = Scope::from(
        [Ability::StartWork, Ability::Publish]
            .into_iter()
            .collect::<Allowed>(),
    );
    assert!(publishes.admit(&push).is_ok());
    let served = super::welcome(api::API_VERSION, publishes, None, CURRENT);
    assert_eq!(served.withheld, [api::Feature::Merge]);
    assert!(!served.features.contains(&api::Feature::Merge));
    for call in [
        api::Call::AskMerge {
            item: "item".into(),
            shown: None,
        },
        api::Call::MergePullRequest {
            item: "item".into(),
            seen: "seen".into(),
            message: None,
            anyway: true,
        },
    ] {
        let refused = publishes.admit(&call).unwrap_err();
        assert_eq!(refused.code, api::ErrorCode::NotAllowed);
        assert!(
            refused.message.contains("merge pull requests"),
            "{}",
            refused.message
        );
        assert!(ALL.admit(&call).is_ok());
    }
    // Allowing it would change nothing where the daemon can't merge.
    let older = Daemon {
        merges: false,
        ..CURRENT
    };
    let served = super::welcome(api::API_VERSION, publishes, None, older);
    assert!(served.withheld.is_empty() && !served.features.contains(&api::Feature::Merge));
    let served = super::welcome(api::API_VERSION, ALL, None, older);
    assert!(!served.features.contains(&api::Feature::Merge));
    let allowed = super::welcome(api::API_VERSION, ALL, None, CURRENT);
    assert!(allowed.features.contains(&api::Feature::StartWork));
    let line = serde_json::to_value(api::ServerLine::Welcome(allowed)).unwrap();
    assert!(line.get("withheld").is_none());
}

#[test]
fn lines_end_at_newlines_and_skip_blank_ones() {
    let mut input = io::Cursor::new(b"{\"a\":1}\r\n\n  \n{\"b\":2}\n{\"c\":3}".to_vec());
    let mut lines = Vec::new();
    while let Ok(Some(line)) = read_line(&mut input) {
        lines.push(String::from_utf8(line).unwrap());
    }
    assert_eq!(lines, [r#"{"a":1}"#, r#"{"b":2}"#, r#"{"c":3}"#]);
}

#[test]
fn an_overlong_line_is_refused_before_it_is_buffered_whole() {
    let mut long = vec![b'x'; api::MAX_CLIENT_LINE_BYTES + 2];
    long.push(b'\n');
    let mut input = io::BufReader::with_capacity(4096, io::Cursor::new(long));
    assert!(matches!(read_line(&mut input), Err(TooLong)));
}

#[test]
fn a_request_from_a_newer_app_is_told_apart_from_a_malformed_one() {
    let (id, error) =
        parse_request(br#"{"type":"request","id":7,"op":"terminal.open","params":{}}"#)
            .unwrap_err();
    assert_eq!(id, Some(7));
    assert_eq!(error.code, api::ErrorCode::UnknownOp);

    let (id, error) =
        parse_request(br#"{"type":"request","id":8,"op":"conversation.send","params":{}}"#)
            .unwrap_err();
    assert_eq!(id, Some(8));
    assert_eq!(error.code, api::ErrorCode::BadRequest);

    let (id, error) = parse_request(b"not json").unwrap_err();
    assert_eq!(id, None);
    assert_eq!(error.code, api::ErrorCode::BadRequest);
}

#[test]
fn a_request_parses_with_its_parameters_and_defaults() {
    let request = parse_request(
        br#"{"type":"request","id":3,"op":"conversation.send","params":{"session":"s","text":"hi","future":true}}"#,
    )
    .unwrap();
    assert_eq!(
        request,
        api::Request {
            id: 3,
            call: api::Call::Send {
                session: "s".into(),
                text: "hi".into(),
                mode: api::SendMode::Send,
                key: None,
            },
        }
    );
    let request = parse_request(br#"{"type":"request","id":4,"op":"sessions.watch"}"#).unwrap();
    assert_eq!(request.call, api::Call::WatchSessions {});
}

#[test]
fn an_op_without_parameters_reads_an_empty_or_future_params_object() {
    for params in [
        r#""#,
        r#","params":null"#,
        r#","params":{}"#,
        r#","params":{"include_closed":true}"#,
    ] {
        let line = format!(r#"{{"type":"request","id":5,"op":"ping"{params}}}"#);
        assert_eq!(
            parse_request(line.as_bytes()).unwrap().call,
            api::Call::Ping {},
            "{line}"
        );
    }
}

#[test]
fn a_send_mode_from_a_newer_app_decodes_so_it_can_be_refused_plainly() {
    let request = parse_request(
        br#"{"type":"request","id":6,"op":"conversation.send","params":{"session":"s","text":"hi","mode":"after_review"}}"#,
    )
    .unwrap();
    assert!(matches!(
        request.call,
        api::Call::Send {
            mode: api::SendMode::Unknown,
            ..
        }
    ));
}

#[test]
fn every_op_the_api_names_is_known_to_the_bridge() {
    for op in api::Call::OPS {
        let line = format!(r#"{{"type":"request","id":1,"op":"{op}"}}"#);
        if let Err((_, error)) = parse_request(line.as_bytes()) {
            assert_ne!(error.code, api::ErrorCode::UnknownOp, "{op}");
        }
    }
}

#[test]
fn saved_command_requests_allow_omitting_input_and_subject() {
    let list = parse_request(br#"{"type":"request","id":1,"op":"list_commands"}"#).unwrap();
    assert_eq!(list.call, api::Call::ListCommands {});

    let run = parse_request(
        br#"{"type":"request","id":2,"op":"run_command","params":{"command_id":"c","revision":2,"idempotency_key":"k","subject":{"host":"github.com","owner":"cli","repo":"cli","kind":"issue","number":10000}}}"#,
    )
    .unwrap();
    assert_eq!(
        run.call,
        api::Call::RunCommand {
            command_id: "c".into(),
            revision: 2,
            subject: Some(api::CommandSubject {
                host: "github.com".into(),
                owner: "cli".into(),
                repo: "cli".into(),
                kind: api::CommandSubjectKind::Issue,
                number: 10_000,
            }),
            input: None,
            idempotency_key: "k".into(),
        },
    );

    let mut no_subject = serde_json::to_value(api::ClientLine::Request(run.clone())).unwrap();
    no_subject["params"]
        .as_object_mut()
        .unwrap()
        .remove("subject");
    let no_subject = parse_request(&serde_json::to_vec(&no_subject).unwrap()).unwrap();
    assert!(matches!(
        no_subject.call,
        api::Call::RunCommand { subject: None, .. }
    ));

    for key in ["command_id", "revision", "idempotency_key"] {
        let mut line = serde_json::to_value(api::ClientLine::Request(run.clone())).unwrap();
        line["params"].as_object_mut().unwrap().remove(key);
        let (id, error) = parse_request(&serde_json::to_vec(&line).unwrap()).unwrap_err();
        assert_eq!(id, Some(2));
        assert_eq!(error.code, api::ErrorCode::BadRequest);
    }
}

#[test]
fn the_phone_reads_everything_sent_before_the_bridge_exits_and_nothing_after() {
    let (outbox, lines) = Outbox::new();
    outbox.ok(1);
    outbox.close("bye".into());
    outbox.ok(2);
    let mut written = Vec::new();
    write_lines(lines, &mut written);
    assert_eq!(
        String::from_utf8(written).unwrap(),
        concat!(
            r#"{"type":"ok","id":1}"#,
            "\n",
            r#"{"type":"event","event":"closing","data":{"message":"bye"}}"#,
            "\n",
        )
    );
}

#[test]
fn conversations_hold_back_while_the_phone_is_behind() {
    let (outbox, lines) = Outbox::new();
    for id in 0..MAX_BACKLOG as u64 {
        assert!(!outbox.congested());
        outbox.ok(id);
    }
    assert!(outbox.congested());
    let writer = thread::spawn(move || write_lines(lines, io::sink()));
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while outbox.congested() {
        assert!(
            std::time::Instant::now() < deadline,
            "the writer drains the backlog"
        );
        thread::sleep(Duration::from_millis(5));
    }
    drop(outbox);
    writer.join().unwrap();
}

#[test]
fn an_answer_must_choose_an_offered_action_and_known_fields() {
    let snapshot = chat::Snapshot {
        requests: vec![chat::Request {
            kind: chat::RequestKind::Question,
            id: "q".into(),
            title: "Which branch?".into(),
            description: String::new(),
            fields: vec![
                chat::Field {
                    id: "branch".into(),
                    label: "Branch".into(),
                    description: String::new(),
                    choices: Vec::new(),
                    multiple: false,
                    secret: false,
                    initial: String::new(),
                    choices_only: false,
                },
                chat::Field {
                    id: "note".into(),
                    label: "Note".into(),
                    description: String::new(),
                    choices: Vec::new(),
                    multiple: false,
                    secret: false,
                    initial: String::new(),
                    choices_only: false,
                },
            ],
            actions: vec![chat::Choice {
                id: "submit".into(),
                label: "Submit".into(),
                description: String::new(),
            }],
            subject: None,
        }],
        ..chat::Snapshot::default()
    };
    let answer = |request: &str, action: &str, field: &str| chat::Command::Answer {
        request_id: request.into(),
        action: action.into(),
        answers: vec![chat::Answer {
            field: field.into(),
            values: vec!["main".into()],
        }],
    };
    let gone = answerable(&snapshot, answer("gone", "submit", "branch")).unwrap_err();
    assert_eq!(gone.code, api::ErrorCode::NotFound);
    assert_eq!(gone.message, chat::PROMPT_GONE);
    assert_eq!(
        answerable(&snapshot, answer("q", "allow", "branch"))
            .unwrap_err()
            .code,
        api::ErrorCode::BadRequest
    );
    assert_eq!(
        answerable(&snapshot, answer("q", "submit", "colour"))
            .unwrap_err()
            .code,
        api::ErrorCode::BadRequest
    );
    assert_eq!(
        answerable(&snapshot, answer("q", "submit", "branch")).unwrap(),
        chat::Command::Answer {
            request_id: "q".into(),
            action: "submit".into(),
            answers: vec![
                chat::Answer {
                    field: "branch".into(),
                    values: vec!["main".into()],
                },
                chat::Answer {
                    field: "note".into(),
                    values: Vec::new(),
                },
            ],
        },
        "a field left out is answered with no values, as the desktop does"
    );
    assert_eq!(
        answerable(&snapshot, chat::Command::Interrupt).unwrap(),
        chat::Command::Interrupt
    );
}

#[test]
fn a_phones_note_reaches_the_host_as_the_answer_to_its_reserved_field() {
    let field = |field: &str, value: &str| api::FieldAnswer {
        field: field.into(),
        values: vec![value.into()],
    };
    assert_eq!(
        answer_command(
            "r".into(),
            chat::DENY.into(),
            Vec::new(),
            "Use staging".into()
        )
        .unwrap(),
        chat::Command::Answer {
            request_id: "r".into(),
            action: chat::DENY.into(),
            answers: vec![chat::Answer {
                field: chat::DENIAL_NOTE.into(),
                values: vec!["Use staging".into()],
            }],
        }
    );
    let chat::Command::Answer { answers, .. } = answer_command(
        "r".into(),
        "allow".into(),
        vec![field("reason", "ci")],
        "  ".into(),
    )
    .unwrap() else {
        panic!("not an answer");
    };
    assert_eq!(answers.len(), 1, "a blank note adds nothing");
    let refused = answer_command(
        "r".into(),
        chat::DENY.into(),
        vec![field(chat::DENIAL_NOTE, "twice")],
        "once".into(),
    )
    .unwrap_err();
    assert_eq!(refused.code, api::ErrorCode::BadRequest);
}

#[test]
fn only_denying_a_request_that_takes_a_note_carries_one() {
    let field = |id: &str| chat::Field {
        id: id.into(),
        label: id.into(),
        description: String::new(),
        choices: Vec::new(),
        multiple: false,
        secret: false,
        initial: String::new(),
        choices_only: false,
    };
    let choice = |id: &str| chat::Choice {
        id: id.into(),
        label: id.into(),
        description: String::new(),
    };
    let request = |id: &str, fields: Vec<chat::Field>| chat::Request {
        kind: chat::RequestKind::Approval,
        id: id.into(),
        title: "Claude: Bash".into(),
        description: String::new(),
        fields,
        actions: vec![choice("allow"), choice(chat::DENY)],
        subject: None,
    };
    let snapshot = chat::Snapshot {
        requests: vec![
            request("noted", vec![field(chat::DENIAL_NOTE)]),
            request("plain", Vec::new()),
        ],
        ..chat::Snapshot::default()
    };
    let answer = |request: &str, action: &str, note: &str| chat::Command::Answer {
        request_id: request.into(),
        action: action.into(),
        answers: vec![chat::Answer {
            field: chat::DENIAL_NOTE.into(),
            values: vec![note.into()],
        }],
    };
    assert_eq!(
        answerable(
            &snapshot,
            answer("noted", chat::DENY, "Use the staging copy")
        )
        .unwrap(),
        answer("noted", chat::DENY, "Use the staging copy")
    );
    for (request, action) in [("noted", "allow"), ("plain", chat::DENY)] {
        let refused = answerable(&snapshot, answer(request, action, "why")).unwrap_err();
        assert_eq!(refused.code, api::ErrorCode::BadRequest);
        assert_eq!(refused.message, "That choice doesn't take a note.");
    }
}

#[test]
fn bridge_presence_reads_an_openssh_connection_without_pairing_metadata() {
    let endpoints = ssh_endpoints("100.101.102.103 4000 fe80::1%en0 22").unwrap();
    assert_eq!(endpoints.from.to_string(), "100.101.102.103");
    assert_eq!(endpoints.to.to_string(), "fe80::1");
    for malformed in [
        "",
        "127.0.0.1 4000 127.0.0.1",
        "localhost 4000 127.0.0.1 22",
        "127.0.0.1 invalid 127.0.0.1 22",
        "127.0.0.1 4000 127.0.0.1 22 comment",
    ] {
        assert!(ssh_endpoints(malformed).is_none(), "{malformed}");
    }
}

/// What the bridge sends for `command` in `snapshot`.
fn answerable(
    snapshot: &chat::Snapshot,
    command: chat::Command,
) -> Result<chat::Command, api::Error> {
    conversation::admissible(snapshot, command)
}

/// A conversation that can do everything the phone's composer offers.
fn capable() -> chat::Snapshot {
    chat::Snapshot {
        capabilities: chat::Capabilities {
            steer: true,
            queue: true,
            compact: true,
            model_selection: true,
            reasoning_selection: true,
            fast_mode: true,
            permission_modes: vec!["default".into(), "plan".into()],
            queue_remove: true,
            send_queued_now: true,
            ..chat::Capabilities::default()
        },
        models: vec![
            chat::Model {
                id: "opus".into(),
                label: "Opus".into(),
                reasoning: vec!["low".into(), "high".into()],
            },
            chat::Model {
                id: "haiku".into(),
                label: "Haiku".into(),
                reasoning: Vec::new(),
            },
        ],
        queued_messages: vec![chat::QueuedMessage {
            id: "q1".into(),
            text: "Also run clippy".into(),
            editable: true,
            delivery: Default::default(),
            attachments: Vec::new(),
        }],
        commands: vec![chat::SlashCommand {
            name: "review".into(),
            description: "Review the diff".into(),
        }],
        skills: vec![chat::Skill {
            name: "release".into(),
            description: "Cut a release".into(),
            invocation: "$release".into(),
        }],
        busy: true,
        ..chat::Snapshot::default()
    }
}

/// `capable`, between turns.
fn idle() -> chat::Snapshot {
    chat::Snapshot {
        busy: false,
        ..capable()
    }
}

fn refusal(snapshot: &chat::Snapshot, command: chat::Command) -> api::Error {
    answerable(snapshot, command).unwrap_err()
}

fn prompt(text: &str, mode: chat::PromptMode) -> chat::Command {
    chat::Command::Prompt {
        text: text.into(),
        attachments: Vec::new(),
        mode,
    }
}

#[test]
fn the_composers_controls_reach_the_daemon_when_the_conversation_offers_them() {
    use chat::Command;
    for (snapshot, command) in [
        (capable(), Command::RemoveQueued { id: "q1".into() }),
        (capable(), Command::SendQueuedNow),
        (
            capable(),
            Command::SetModel {
                model: "opus".into(),
                reasoning: Some("high".into()),
            },
        ),
        (
            capable(),
            Command::SetModel {
                model: "haiku".into(),
                reasoning: None,
            },
        ),
        (
            capable(),
            Command::SetPermissionMode {
                mode: "plan".into(),
            },
        ),
        (capable(), Command::SetFastMode { enabled: true }),
        (idle(), Command::Compact),
    ] {
        assert_eq!(answerable(&snapshot, command.clone()).unwrap(), command);
    }
}

#[test]
fn a_paused_conversation_takes_what_an_idle_one_does() {
    let paused = chat::Snapshot {
        exited: true,
        provider_parked: true,
        ..idle()
    };
    let model = chat::Command::SetModel {
        model: "haiku".into(),
        reasoning: None,
    };
    assert_eq!(answerable(&paused, model.clone()).unwrap(), model);
    let state = translate::conversation_state(&paused);
    assert!(state.ready && !state.exited);
    assert_eq!(state.activity, api::Activity::Idle);

    // So does one whose provider ended in a conversation it can be resumed in.
    let ended = chat::Snapshot {
        provider_parked: false,
        session_id: Some("resumable".into()),
        ..paused.clone()
    };
    assert_eq!(answerable(&ended, model.clone()).unwrap(), model);
    let state = translate::conversation_state(&ended);
    assert!(state.ready && !state.exited);

    // One that never had an ID, or only shows its history, stays read-only.
    for ended in [
        chat::Snapshot {
            session_id: None,
            ..ended
        },
        chat::Snapshot {
            read_only_reason: Some("Open elsewhere".into()),
            ..paused
        },
    ] {
        assert!(translate::conversation_state(&ended).exited);
        refusal(&ended, model.clone());
    }
}

#[test]
fn a_control_the_provider_lacks_is_refused_before_the_daemon_sees_it() {
    use chat::Command;
    let lacking = chat::Snapshot {
        capabilities: chat::Capabilities::default(),
        ..idle()
    };
    for command in [
        Command::RemoveQueued { id: "q1".into() },
        Command::SendQueuedNow,
        Command::SetModel {
            model: "opus".into(),
            reasoning: None,
        },
        Command::SetFastMode { enabled: false },
        Command::Compact,
    ] {
        assert_eq!(
            refusal(&lacking, command.clone()).code,
            api::ErrorCode::NotAllowed,
            "{command:?}"
        );
    }
    assert_eq!(
        refusal(
            &lacking,
            Command::SetPermissionMode {
                mode: "plan".into()
            }
        )
        .code,
        api::ErrorCode::BadRequest
    );
}

/// Whether the current model has levels says nothing of the next one's: a
/// level is checked against the model it is chosen with.
#[test]
fn a_reasoning_level_belongs_to_the_model_it_is_chosen_with() {
    let current_has_none = chat::Snapshot {
        capabilities: chat::Capabilities {
            reasoning_selection: false,
            ..capable().capabilities
        },
        ..capable()
    };
    let switch = |model: &str, level: &str| chat::Command::SetModel {
        model: model.into(),
        reasoning: Some(level.into()),
    };
    assert_eq!(
        answerable(&current_has_none, switch("opus", "high")).unwrap(),
        switch("opus", "high")
    );
    for (model, level) in [("opus", "max"), ("haiku", "low")] {
        assert_eq!(
            refusal(&current_has_none, switch(model, level)).code,
            api::ErrorCode::BadRequest,
            "{model} {level}"
        );
    }
    assert_eq!(
        translate::catalog(&current_has_none, cagents::agent::Provider::Claude).models[0].reasoning,
        ["low", "high"]
    );
}

#[test]
fn a_control_acting_on_a_state_the_computer_moved_past_says_so() {
    use chat::Command;
    let mut snapshot = capable();
    assert_eq!(
        refusal(&snapshot, Command::RemoveQueued { id: "sent".into() }).code,
        api::ErrorCode::NotFound
    );
    assert_eq!(
        refusal(
            &snapshot,
            Command::SetModel {
                model: "sonnet".into(),
                reasoning: None,
            }
        )
        .code,
        api::ErrorCode::BadRequest
    );
    assert_eq!(
        refusal(&snapshot, Command::Compact).code,
        api::ErrorCode::NotAllowed,
        "compaction waits for the turn, as on the desktop"
    );
    snapshot.queued_messages.clear();
    assert_eq!(
        refusal(&snapshot, Command::SendQueuedNow).code,
        api::ErrorCode::NotFound
    );
    let mut read_only = idle();
    read_only.read_only_reason = Some("Saved history".into());
    assert_eq!(
        refusal(&read_only, Command::Compact).code,
        api::ErrorCode::NotAllowed
    );
}

/// A steer and a message handed to the agent have the same timing, but the
/// steer can still be taken back. A follow-up waits for another turn.
#[test]
fn next_step_is_independent_of_whether_the_agent_already_has_the_message() {
    let mut snapshot = capable();
    let mut steer = chat::QueuedMessage::new("steer".into(), "Start with checkout.".into());
    steer.delivery = chat::QueueDelivery::NextStep;
    snapshot.queued_messages.push(steer);
    let queued = translate::conversation_state(&snapshot).queued;
    assert_eq!(queued[0].timing, Some(api::QueueTiming::NextTurn));
    assert_eq!(queued[1].timing, Some(api::QueueTiming::NextStep));
    assert!(!queued[1].with_agent);
    snapshot.queued_messages.remove(0);
    let remove = chat::Command::RemoveQueued { id: "steer".into() };
    assert_eq!(answerable(&snapshot, remove.clone()).unwrap(), remove);
    assert!(snapshot.send_now_askable());
}

#[test]
fn a_steer_can_wait_for_compaction_or_be_taken_back_by_stop() {
    use api::QueueTiming;
    let mut snapshot = capable();
    snapshot.queued_messages[0].delivery = chat::QueueDelivery::NextStep;
    let when = |snapshot: &chat::Snapshot| translate::conversation_state(snapshot).queued[0].timing;
    snapshot.compacting = true;
    assert_eq!(when(&snapshot), Some(QueueTiming::AfterCompaction));
    snapshot.detail = chat::TURN_STOPPING.into();
    assert_eq!(when(&snapshot), Some(QueueTiming::NextTurn));
    snapshot.capabilities.queue_holds = true;
    assert_eq!(when(&snapshot), Some(QueueTiming::Held));
    snapshot.busy = false;
    snapshot.compacting = false;
    snapshot.detail.clear();
    assert_eq!(when(&snapshot), Some(QueueTiming::Held));
    snapshot.capabilities.queue_holds = false;
    assert_eq!(when(&snapshot), Some(QueueTiming::NextStep));
    snapshot.queued_messages[0].delivery = chat::QueueDelivery::NextTurn;
    snapshot.busy = true;
    snapshot.compacting = true;
    assert_eq!(when(&snapshot), Some(QueueTiming::NextTurn));
    snapshot.queued_messages[0].delivery = chat::QueueDelivery::WithAgent;
    snapshot.detail = chat::TURN_STOPPING.into();
    snapshot.capabilities.queue_holds = true;
    assert_eq!(when(&snapshot), Some(QueueTiming::NextStep));
}

/// A message already with the agent can't be removed from the phone, and
/// Send now has nothing to send while it is all that waits.
#[test]
fn a_message_with_the_agent_cannot_be_removed_or_sent_early() {
    use chat::Command;
    let mut snapshot = capable();
    let mut steered = chat::QueuedMessage::new("steered".into(), "Only the unit tests.".into());
    steered.delivery = chat::QueueDelivery::WithAgent;
    snapshot.queued_messages = vec![steered];
    let queued = translate::conversation_state(&snapshot).queued;
    assert!(queued[0].with_agent);
    assert_eq!(queued[0].timing, Some(api::QueueTiming::NextStep));
    assert_eq!(
        refusal(
            &snapshot,
            Command::RemoveQueued {
                id: "steered".into()
            }
        )
        .code,
        api::ErrorCode::NotAllowed
    );
    assert!(!snapshot.send_now_askable());
    assert_eq!(
        refusal(&snapshot, Command::SendQueuedNow).code,
        api::ErrorCode::NotFound
    );
}

/// Fast mode the person has only to ask for can be turned on; one the
/// provider keeps off says why in words, and can still be turned off.
#[test]
fn fast_mode_is_refused_only_for_what_the_person_cannot_change() {
    use chat::Command;
    let mut snapshot = capable();
    for opt_in in ["preference", "sdk_opt_in_required"] {
        snapshot.fast_mode = Some(chat::FastMode {
            state: chat::FastModeState::Off,
            disabled_reason: Some(opt_in.into()),
        });
        assert_eq!(
            answerable(&snapshot, Command::SetFastMode { enabled: true }).unwrap(),
            Command::SetFastMode { enabled: true },
            "{opt_in}"
        );
        let state = translate::conversation_state(&snapshot);
        assert_eq!(state.fast_mode.unwrap().disabled_reason, None, "{opt_in}");
    }
    snapshot.fast_mode = Some(chat::FastMode {
        state: chat::FastModeState::Off,
        disabled_reason: Some("unsupported_model".into()),
    });
    let said = "Fast mode is unavailable for the selected model.";
    assert_eq!(
        refusal(&snapshot, Command::SetFastMode { enabled: true }).message,
        said
    );
    assert_eq!(
        translate::conversation_state(&snapshot)
            .fast_mode
            .unwrap()
            .disabled_reason
            .as_deref(),
        Some(said)
    );
    assert_eq!(
        answerable(&snapshot, Command::SetFastMode { enabled: false }).unwrap(),
        Command::SetFastMode { enabled: false },
        "a disabled fast mode can still be turned off"
    );
}

/// Send now is offered and taken exactly when the desktop offers it: into a
/// running turn, or with a queue held after a stop, and not while a request
/// is under way, declined, or a stop is still settling.
#[test]
fn send_now_is_asked_for_only_when_the_queue_can_go() {
    use chat::Command;
    let offered = |snapshot: &chat::Snapshot| {
        translate::conversation_state(snapshot)
            .controls
            .unwrap()
            .send_queued_now
    };
    let running = capable();
    assert!(offered(&running));
    assert!(answerable(&running, Command::SendQueuedNow).is_ok());
    // Between turns, Claude sends the queue itself.
    assert!(!offered(&idle()));
    assert_eq!(
        refusal(&idle(), Command::SendQueuedNow).code,
        api::ErrorCode::NotAllowed
    );
    // A queue held after a stop goes when asked.
    let mut held = idle();
    held.capabilities.send_queued_now = false;
    held.capabilities.queue_holds = true;
    assert!(offered(&held));
    assert!(answerable(&held, Command::SendQueuedNow).is_ok());
    for (send_now, said) in [
        (chat::SendNow::Requested, "The queue is already on its way."),
        (
            chat::SendNow::Declined,
            "The agent couldn’t take the queue early.",
        ),
    ] {
        let asked = chat::Snapshot {
            send_now: Some(send_now),
            ..capable()
        };
        assert!(!offered(&asked));
        assert_eq!(refusal(&asked, Command::SendQueuedNow).message, said);
    }
    let stopping = chat::Snapshot {
        detail: chat::TURN_STOPPING.into(),
        ..capable()
    };
    assert!(!offered(&stopping));
    assert!(answerable(&stopping, Command::SendQueuedNow).is_err());
}

/// Whether one allows more or less than the turn has, the computer settles what
/// that means for it.
#[test]
fn any_offered_permissions_can_be_chosen_during_a_turn() {
    let mut snapshot = capable();
    snapshot.busy = true;
    snapshot.permission_mode = Some("workspaceWrite".into());
    let offered = ["readOnly", "workspaceWrite", "yolo"].map(String::from);
    snapshot.capabilities.permission_modes = offered.to_vec();
    for mode in offered {
        let change = chat::Command::SetPermissionMode { mode };
        let admitted = conversation::admissible(&snapshot, change.clone()).unwrap();
        assert_eq!(admitted, change);
    }
    let change = chat::Command::SetPermissionMode {
        mode: "future".into(),
    };
    conversation::admissible(&snapshot, change).unwrap_err();
}

/// A message from the phone goes out as the same draft would from the
/// desktop: a command sent outright runs, in the provider's spelling; a
/// skill is named as the provider loads it; anything steered or queued is
/// words to the turn.
#[test]
fn a_message_resolves_as_the_desktop_composer_resolves_it() {
    use chat::{Command, PromptMode};
    let snapshot = idle();
    for (sent, became) in [
        (
            "/Review src/lib.rs",
            Command::Slash {
                command: "/review src/lib.rs".into(),
            },
        ),
        ("/compact", Command::Compact),
        ("/release 2.0", prompt("$release 2.0", PromptMode::Send)),
        (
            "/nonesuch and more",
            prompt("/nonesuch and more", PromptMode::Send),
        ),
        ("//review", prompt("//review", PromptMode::Send)),
    ] {
        assert_eq!(
            answerable(&snapshot, prompt(sent, PromptMode::Send)).unwrap(),
            became,
            "{sent}"
        );
    }
    for mode in [PromptMode::Steer, PromptMode::Queue] {
        assert_eq!(
            answerable(&capable(), prompt("/review", mode)).unwrap(),
            prompt("/review", mode)
        );
        assert_eq!(
            answerable(&capable(), prompt("/release now", mode)).unwrap(),
            prompt("$release now", mode),
            "a skill loads whichever way it reaches the turn"
        );
        assert_eq!(
            refusal(&capable(), prompt("/permissions", mode)).code,
            api::ErrorCode::BadRequest
        );
    }
    // Without permissions to manage, /permissions is the provider's to read.
    let without = chat::Snapshot {
        capabilities: chat::Capabilities {
            permission_modes: Vec::new(),
            ..idle().capabilities
        },
        ..idle()
    };
    assert_eq!(
        answerable(&without, prompt("/permissions", PromptMode::Send)).unwrap(),
        prompt("/permissions", PromptMode::Send)
    );
    // A photo goes only with a message.
    let with_photo = Command::Prompt {
        text: "/review".into(),
        attachments: vec![chat::Attachment::file("shot.png")],
        mode: PromptMode::Send,
    };
    assert_eq!(
        refusal(&snapshot, with_photo).message,
        "Commands can't take photos or files. Remove them to send."
    );
    // Sent outright mid-turn, a command would only be refused on arrival.
    assert_eq!(
        refusal(&capable(), prompt("/review", PromptMode::Send)).code,
        api::ErrorCode::NotAllowed
    );
}

#[test]
fn every_new_op_is_known_so_an_unparseable_one_reads_as_malformed() {
    for op in [
        "conversation.remove_queued",
        "conversation.send_queued_now",
        "conversation.set_model",
        "conversation.set_permission_mode",
        "conversation.set_fast_mode",
        "conversation.compact",
        "request.answer",
    ] {
        let line = format!(r#"{{"type":"request","id":3,"op":"{op}","params":{{}}}}"#);
        let (id, error) = parse_request(line.as_bytes()).unwrap_err();
        assert_eq!(id, Some(3));
        assert_eq!(error.code, api::ErrorCode::BadRequest, "{op}");
    }
}

#[test]
fn an_unwatched_answer_parses_with_its_note_and_defaults() {
    let request = parse_request(
        br#"{"type":"request","id":9,"op":"request.answer","params":{"session":"s","token":"t","action":"deny","note":"Not yet."}}"#,
    )
    .unwrap();
    assert_eq!(
        request.call,
        api::Call::AnswerRequest {
            session: "s".into(),
            token: "t".into(),
            action: "deny".into(),
            answers: Vec::new(),
            note: "Not yet.".into(),
        }
    );
}

/// What [`answering_daemon`] does after the handshake.
enum DaemonAnswer {
    /// Nothing more.
    HandshakeOnly,
    /// Stops reading before the handshake ends, so no request after it
    /// can be written.
    StopsReading,
    /// Reads the answer and closes the connection without replying.
    HangUp,
    /// Reads the answer and replies.
    Reply(Box<cagents::terminal::ipc::ServerMessage>),
}

/// A daemon on the other end of `stream` that completes the handshake,
/// offering `offer`'s named operations, takes the one named request after
/// it as `answer` says, and returns that request.
fn answering_daemon(
    mut stream: std::os::unix::net::UnixStream,
    offer: cagents::terminal::ipc::capabilities::Capabilities,
    answer: DaemonAnswer,
) -> thread::JoinHandle<Option<cagents::terminal::ipc::named::ChatAnswerPending>> {
    use cagents::{
        model::{BootId, HostIncarnation, HostSessionId, HostSessionProof},
        terminal::ipc::{
            ClientEnvelope, FrameCodec, MAX_FRAME_BYTES, PROTOCOL_VERSION, ServerEnvelope,
            ServerMessage, ServerResponse,
            named::{ChatAnswerPending, ChatAnswerPendingReply, Frame, NamedEnvelope, Operation},
            read_frame, write_frame,
        },
    };
    thread::spawn(move || {
        let mut reader = stream.try_clone().unwrap();
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("session"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        };
        let hello = read_frame::<ClientEnvelope>(&mut reader)
            .unwrap()
            .expect("a handshake");
        let welcome = ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(hello.request_id),
            proof: proof.clone(),
            message: ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: proof.clone(),
                    resumed: Vec::new(),
                },
            },
        };
        if matches!(answer, DaemonAnswer::StopsReading) {
            stream.shutdown(std::net::Shutdown::Read).unwrap();
        }
        write_frame(&mut stream, &offer.with_frame(welcome)).unwrap();
        if matches!(
            answer,
            DaemonAnswer::HandshakeOnly | DaemonAnswer::StopsReading
        ) {
            return None;
        }
        let Frame::Named(request) = FrameCodec::new(MAX_FRAME_BYTES)
            .read_decoding(&mut reader, Frame::<ClientEnvelope>::decode)
            .unwrap()
            .expect("an answer")
        else {
            panic!("expected a named request");
        };
        assert_eq!(request.capability(), Some(ChatAnswerPending::CAPABILITY));
        let DaemonAnswer::Reply(reply) = answer else {
            return Some(request.decode_payload().unwrap());
        };
        match *reply {
            ServerMessage::Response {
                response: ServerResponse::Accepted,
            } => {
                let answer = NamedEnvelope::new(
                    PROTOCOL_VERSION,
                    request.request_id,
                    proof,
                    ChatAnswerPending::CAPABILITY,
                    ChatAnswerPendingReply,
                )
                .unwrap();
                write_frame(&mut stream, &answer.wire()).unwrap();
            }
            message => write_frame(
                &mut stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request.request_id),
                    proof,
                    message,
                },
            )
            .unwrap(),
        }
        Some(request.decode_payload().unwrap())
    })
}

/// Sends the phone's `line` through a bridge whose daemon takes the answer,
/// on a connection of its own, as `answer` says, returning what the daemon
/// was asked and what the phone was told.
fn answer_unwatched(
    line: &str,
    answer: DaemonAnswer,
) -> (
    cagents::terminal::ipc::named::ChatAnswerPending,
    api::ServerLine,
) {
    let (asked, told) = try_answer_unwatched(line, answer);
    (asked.expect("an answer"), told)
}

/// [`answer_unwatched`], when the daemon may not get the answer.
fn try_answer_unwatched(
    line: &str,
    answer: DaemonAnswer,
) -> (
    Option<cagents::terminal::ipc::named::ChatAnswerPending>,
    api::ServerLine,
) {
    use cagents::terminal::ipc::capabilities::Capabilities;
    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("daemon");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let (bridge_end, daemon_end) = std::os::unix::net::UnixStream::pair().unwrap();
    let main = answering_daemon(
        daemon_end,
        Capabilities::supported(),
        DaemonAnswer::HandshakeOnly,
    );
    let control = ControlClient::from_stream(bridge_end).unwrap();
    assert!(main.join().unwrap().is_none());
    assert!(control.answers_pending());
    let answering = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        answering_daemon(stream, Capabilities::supported(), answer)
            .join()
            .unwrap()
    });
    let (outbox, lines) = Outbox::new();
    let mut bridge = Bridge::new(socket, ALL, control, outbox, None);
    // The phone's line is answered later, off the bridge's loop.
    assert_eq!(bridge.handle(line.as_bytes()), None);
    let asked = answering.join().unwrap();
    let told = match lines
        .outgoing
        .recv_timeout(Duration::from_secs(10))
        .unwrap()
    {
        Outgoing::Line(line) => *line,
        _ => panic!("expected a line for the phone"),
    };
    (asked, told)
}

#[test]
fn a_daemon_that_takes_no_unwatched_answers_is_not_offered_them() {
    let (bridge_end, daemon_end) = std::os::unix::net::UnixStream::pair().unwrap();
    let daemon = answering_daemon(
        daemon_end,
        cagents::terminal::ipc::capabilities::Capabilities::default(),
        DaemonAnswer::HandshakeOnly,
    );
    let control = ControlClient::from_stream(bridge_end).unwrap();
    assert!(daemon.join().unwrap().is_none());
    assert!(!control.answers_pending());
}

#[test]
fn an_unwatched_answer_reaches_the_daemon_by_token_with_its_note_and_a_short_expiry() {
    use cagents::terminal::ipc::{ServerMessage, ServerResponse};
    let chat_id = TerminalId::new();
    let before = chat::now_ms().unwrap();
    let (asked, told) = answer_unwatched(
        &format!(
            r#"{{"type":"request","id":4,"op":"request.answer","params":{{"session":"{chat_id}","token":"tok","action":"deny","note":"Use staging."}}}}"#
        ),
        DaemonAnswer::Reply(Box::new(ServerMessage::Response {
            response: ServerResponse::Accepted,
        })),
    );
    assert_eq!(asked.chat_id, chat_id.as_uuid());
    assert_eq!(asked.token, "tok");
    assert_eq!(asked.action, "deny");
    assert_eq!(
        asked.answers,
        vec![cagents::terminal::ipc::named::PendingFieldAnswer {
            field: chat::DENIAL_NOTE.into(),
            values: vec!["Use staging.".into()],
        }]
    );
    let wait = UNWATCHED_ANSWER_WAIT.as_millis() as u64;
    assert!((before + wait..=chat::now_ms().unwrap() + wait).contains(&asked.expires_at_ms));
    assert!(
        matches!(told, api::ServerLine::Ok { id: 4, .. }),
        "{told:?}"
    );
}

#[test]
fn an_unwatched_answer_the_daemon_refuses_reads_as_what_went_wrong() {
    use cagents::terminal::ipc::{ProtocolError, ProtocolErrorCode, ServerMessage};
    let chat_id = TerminalId::new();
    for (code, message, retryable, expected) in [
        (
            ProtocolErrorCode::TerminalNotFound,
            chat::REVIEW_SUPERSEDED,
            false,
            api::ErrorCode::NotFound,
        ),
        (
            ProtocolErrorCode::NotAdmitted,
            chat::ANSWER_LASTING,
            false,
            api::ErrorCode::NotAllowed,
        ),
        (
            ProtocolErrorCode::NotAdmitted,
            chat::ANSWER_NOT_PLAIN,
            false,
            api::ErrorCode::NotAllowed,
        ),
        // An answer that doesn't fit the request, as the daemon reads it.
        (
            ProtocolErrorCode::InvalidRequest,
            "The answer names an action the request doesn't offer",
            false,
            api::ErrorCode::BadRequest,
        ),
        // Not given.
        (
            ProtocolErrorCode::TerminalUnavailable,
            "the cagents daemon is shutting down",
            true,
            api::ErrorCode::Unavailable,
        ),
        // A daemon draining refuses for good, before the session sees it.
        (
            ProtocolErrorCode::TerminalUnavailable,
            "Daemon is shutting down",
            false,
            api::ErrorCode::Unavailable,
        ),
        // Taken without being confirmed.
        (
            ProtocolErrorCode::TerminalUnavailable,
            chat::ANSWER_UNCONFIRMED,
            false,
            api::ErrorCode::OutcomeUnknown,
        ),
    ] {
        let (_, told) = answer_unwatched(
            &format!(
                r#"{{"type":"request","id":5,"op":"request.answer","params":{{"session":"{chat_id}","token":"stale","action":"allow"}}}}"#
            ),
            DaemonAnswer::Reply(Box::new(ServerMessage::Error(ProtocolError {
                code,
                message: message.into(),
                retryable,
            }))),
        );
        assert!(
            matches!(&told, api::ServerLine::Error { id: Some(5), error } if error.code == expected),
            "{code:?} {message}: {told:?}"
        );
    }
}

#[test]
fn an_unwatched_answer_carries_a_note_only_as_its_note() {
    let error = field_answers(
        vec![api::FieldAnswer {
            field: chat::DENIAL_NOTE.into(),
            values: vec!["sneaky".into()],
        }],
        String::new(),
    )
    .unwrap_err();
    assert_eq!(error.code, api::ErrorCode::BadRequest);
}

#[test]
fn an_unwatched_answer_whose_reply_never_comes_may_have_been_given() {
    let chat_id = TerminalId::new();
    let (_, told) = answer_unwatched(
        &format!(
            r#"{{"type":"request","id":6,"op":"request.answer","params":{{"session":"{chat_id}","token":"tok","action":"allow"}}}}"#
        ),
        DaemonAnswer::HangUp,
    );
    assert!(
        matches!(&told, api::ServerLine::Error { id: Some(6), error } if error.code == api::ErrorCode::OutcomeUnknown),
        "{told:?}"
    );
}

/// An answer that couldn't be written to the daemon was not given, so it
/// can be given again.
#[test]
fn an_unwatched_answer_the_daemon_never_read_was_not_given() {
    let chat_id = TerminalId::new();
    let (asked, told) = try_answer_unwatched(
        &format!(
            r#"{{"type":"request","id":7,"op":"request.answer","params":{{"session":"{chat_id}","token":"tok","action":"allow"}}}}"#
        ),
        DaemonAnswer::StopsReading,
    );
    assert!(asked.is_none());
    assert!(
        matches!(&told, api::ServerLine::Error { id: Some(7), error } if error.code == api::ErrorCode::Unavailable),
        "{told:?}"
    );
}

/// Each one-tap answer a Claude approval's summary offers, sent back as the
/// phone sends it, reaches the daemon as an answer the request completes.
#[test]
fn a_one_tap_answer_is_sent_as_offered() {
    use cagents::terminal::ipc::{ServerMessage, ServerResponse};
    let choice = |id: &str, label: &str| chat::Choice {
        id: id.into(),
        label: label.into(),
        description: String::new(),
    };
    let request = chat::Request {
        kind: chat::RequestKind::Approval,
        id: "toolu_1".into(),
        title: "Claude: Bash".into(),
        description: "Run the tests\n\n```sh\ncargo test\n```".into(),
        fields: vec![chat::Field {
            id: chat::DENIAL_NOTE.into(),
            label: "Tell Claude what to do instead".into(),
            description: String::new(),
            choices: Vec::new(),
            multiple: false,
            secret: false,
            initial: String::new(),
            choices_only: false,
        }],
        actions: vec![
            choice("allow", "Allow once"),
            choice("allow_session", "Allow for session"),
            choice("deny", "Deny"),
        ],
        subject: None,
    };
    // As Claude's adapter reads it: the command it runs, and its actions
    // by ID.
    let reading = chat::RequestReading {
        line: Some(chat::ApprovalLine {
            tool: "Bash".into(),
            target: chat::ApprovalTarget::Command("cargo test".into()),
            whole: true,
        }),
        answers: request
            .actions
            .iter()
            .filter_map(|action| {
                request
                    .plain_answer_by_id(&action.id)
                    .map(|reading| (action.id.clone(), reading))
            })
            .collect(),
    };
    let summary = request.summary(None, Some(&reading)).unwrap();
    assert_eq!(summary.quick.len(), 2);
    let chat_id = TerminalId::new();
    for quick in summary.quick {
        let answers: Vec<_> = quick
            .answers
            .iter()
            .map(|answer| api::FieldAnswer {
                field: answer.field.clone(),
                values: answer.values.clone(),
            })
            .collect();
        let line = serde_json::json!({
            "type": "request",
            "id": 7,
            "op": "request.answer",
            "params": {
                "session": chat_id.to_string(),
                "token": summary.token,
                "action": quick.action,
                "answers": answers,
            },
        });
        let (asked, told) = answer_unwatched(
            &line.to_string(),
            DaemonAnswer::Reply(Box::new(ServerMessage::Response {
                response: ServerResponse::Accepted,
            })),
        );
        assert!(
            matches!(told, api::ServerLine::Ok { id: 7, .. }),
            "{told:?}"
        );
        assert!(
            request
                .complete_answer(
                    asked.action,
                    asked.answers.into_iter().map(Into::into).collect()
                )
                .is_ok()
        );
    }
}

fn bridge_watching_conversation() -> (
    Bridge,
    TerminalId,
    std::sync::mpsc::Receiver<conversation::Command>,
    Lines,
) {
    let (bridge_end, daemon_end) = std::os::unix::net::UnixStream::pair().unwrap();
    let daemon = answering_daemon(
        daemon_end,
        cagents::terminal::ipc::capabilities::Capabilities::supported(),
        DaemonAnswer::HandshakeOnly,
    );
    let control = ControlClient::from_stream(bridge_end).unwrap();
    assert!(daemon.join().unwrap().is_none());
    let (outbox, lines) = Outbox::new();
    let bridge = Bridge::new(PathBuf::from("/nonexistent"), ALL, control, outbox, None);
    let session = TerminalId::new();
    let (watch, commands) = conversation::Watch::for_test();
    bridge
        .conversations
        .lock()
        .unwrap()
        .insert(session, (1, watch));
    (bridge, session, commands, lines)
}

/// A `conversation.send_images` request carrying the maximum allowed payload
/// (five 512 KiB PNGs plus 64 KiB of text) passes `read_line` under the 4 MiB
/// client line limit and dispatches intact to the watched conversation (#8191).
#[test]
fn largest_send_images_request_reads_and_dispatches_to_conversation() {
    let (mut bridge, session, commands, _lines) = bridge_watching_conversation();
    // Base64 length for 512 KiB of raw PNG bytes: ceil(524_288 / 3) * 4 = 699_052.
    let encoded_len = (512 * 1024usize).div_ceil(3) * 4;
    let png_base64 = "A".repeat(encoded_len);
    let text = "t".repeat(64 * 1024);
    let images: Vec<_> = (1..=api::MAX_UPLOAD_IMAGES)
        .map(|i| {
            serde_json::json!({
                "name": format!("shot-{i}.png"),
                "png_base64": png_base64,
            })
        })
        .collect();
    let mut raw = serde_json::to_vec(&serde_json::json!({
        "type": "request",
        "id": 42,
        "op": "conversation.send_images",
        "params": {
            "session": session.to_string(),
            "text": text,
            "mode": "queue",
            "images": images,
        },
    }))
    .unwrap();
    assert!(
        raw.len() <= api::MAX_CLIENT_LINE_BYTES,
        "largest allowed send_images request ({} bytes) must fit MAX_CLIENT_LINE_BYTES ({})",
        raw.len(),
        api::MAX_CLIENT_LINE_BYTES
    );
    raw.push(b'\n');

    let mut input = io::BufReader::with_capacity(4096, io::Cursor::new(raw));
    let line = read_line(&mut input)
        .ok()
        .flatten()
        .expect("largest send_images line must pass read_line");
    assert_eq!(bridge.handle(&line), None);

    match commands.recv_timeout(Duration::from_secs(5)).unwrap() {
        conversation::Command::AttachedPrompt {
            id,
            text: got_text,
            images: got_images,
            mode,
            ..
        } => {
            assert_eq!(id, 42);
            assert_eq!(got_text.len(), 64 * 1024);
            assert_eq!(mode, api::SendMode::Queue);
            assert_eq!(got_images.len(), api::MAX_UPLOAD_IMAGES);
            assert!(
                got_images
                    .iter()
                    .all(|img| img.png_base64.len() == encoded_len)
            );
        }
        _ => panic!("expected AttachedPrompt"),
    }
}

/// While one upload holds the bridge's upload slot, a second
/// `conversation.send_images` is refused with "Another photo or file is still sending."
/// until the first upload finishes and drops its slot (#8191).
#[test]
fn send_images_is_refused_while_another_upload_holds_the_slot() {
    let (mut bridge, session, commands, lines) = bridge_watching_conversation();
    let request = |id: u64| {
        serde_json::to_vec(&serde_json::json!({
            "type": "request",
            "id": id,
            "op": "conversation.send_images",
            "params": {
                "session": session.to_string(),
                "text": "check",
                "mode": "send",
                "images": [
                    {"name": "a.png", "png_base64": "YQ=="},
                    {"name": "b.png", "png_base64": "Yg=="},
                ],
            },
        }))
        .unwrap()
    };

    assert_eq!(bridge.handle(&request(1)), None);
    let first_slot = match commands.recv_timeout(Duration::from_secs(5)).unwrap() {
        conversation::Command::AttachedPrompt { id: 1, slot, .. } => slot,
        _ => panic!("expected first AttachedPrompt"),
    };

    assert_eq!(bridge.handle(&request(2)), None);
    let refused = match lines.outgoing.recv_timeout(Duration::from_secs(5)).unwrap() {
        Outgoing::Line(line) => *line,
        _ => panic!("expected an error line for the second upload"),
    };
    assert!(
        matches!(
            &refused,
            api::ServerLine::Error { id: Some(2), error }
                if error.code == api::ErrorCode::Unavailable
                    && error.message == "Another photo or file is still sending."
        ),
        "{refused:?}"
    );

    drop(first_slot);
    assert_eq!(bridge.handle(&request(3)), None);
    assert!(matches!(
        commands.recv_timeout(Duration::from_secs(5)).unwrap(),
        conversation::Command::AttachedPrompt { id: 3, .. }
    ));
}
