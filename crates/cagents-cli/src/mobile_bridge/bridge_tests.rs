use super::*;
use std::time::Duration;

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
    let line = serde_json::to_value(api::ServerLine::Welcome(welcome(api_version))).unwrap();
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
            "request_summaries"
        ])
    );
}

#[test]
fn every_advertised_feature_is_named_and_the_legacy_flag_agrees() {
    let welcome = welcome(api::API_VERSION);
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
    use conversation::answerable;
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
    assert_eq!(
        answerable(&snapshot, answer("gone", "submit", "branch"))
            .unwrap_err()
            .code,
        api::ErrorCode::NotFound
    );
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
    use conversation::answerable;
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
